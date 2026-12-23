//! Device resources shared by all renderers on the UI thread.
use super::{BACKEND, GpuAtlas, Instance, ms};
use crate::cache::LineLayoutCache;
use std::{
    cell::RefCell,
    collections::HashMap,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

thread_local! {
    // The native window thread is unique. These weak slots neither keep the
    // last renderer alive nor share devices between independent test threads.
    static NATIVE: RefCell<Weak<GpuContext>> = const { RefCell::new(Weak::new()) };
    static HEADLESS: RefCell<Weak<GpuContext>> = const { RefCell::new(Weak::new()) };
}

#[derive(Debug)]
pub(super) struct GpuContext {
    pub(super) instance: wgpu::Instance,
    pub(super) device: wgpu::Device,
    pub(super) queue: wgpu::Queue,
    pub(super) atlas: RefCell<GpuAtlas>,
    pub(super) layouts: RefCell<LineLayoutCache>,
    pub(super) atlas_layout: wgpu::BindGroupLayout,
    pub(super) screen_layout: wgpu::BindGroupLayout,
    pub(super) sampler: wgpu::Sampler,
    adapter: wgpu::Adapter,
    shader: wgpu::ShaderModule,
    layout: wgpu::PipelineLayout,
    pipelines: RefCell<HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>>,
    cache: Option<wgpu::PipelineCache>,
    cache_path: Option<PathBuf>,
    pub(super) cache_loaded_bytes: usize,
    pub(super) has_queries: bool,
    lost: Arc<AtomicBool>,
    /// Why the hardware adapter was abandoned for WARP, if it was.
    software_fallback: Option<String>,
}

#[derive(Default)]
pub(super) struct CreationTimes {
    pub(super) device_ms: f64,
    pub(super) shader_ms: f64,
    pub(super) pipeline_ms: f64,
}

/// A shared context together with the surface it was configured for.
#[cfg(windows)]
type SurfaceContext = (
    Rc<GpuContext>,
    wgpu::Surface<'static>,
    wgpu::SurfaceConfiguration,
    CreationTimes,
);

impl GpuContext {
    pub(super) fn for_surface<D>(
        display: Option<D>,
        create_surface: impl Fn(&wgpu::Instance) -> Result<wgpu::Surface<'static>, String>,
        configure: impl Fn(
            &wgpu::Surface<'static>,
            &wgpu::Adapter,
            &wgpu::Device,
        ) -> Result<wgpu::SurfaceConfiguration, String>,
        timestamps: bool,
        cache_dir: &Path,
        mut adapter_selected: impl FnMut(&wgpu::AdapterInfo) -> Result<(), String>,
        phase: &mut impl FnMut(&'static str),
    ) -> Result<
        (
            Rc<Self>,
            wgpu::Surface<'static>,
            wgpu::SurfaceConfiguration,
            CreationTimes,
        ),
        String,
    >
    where
        D: wgpu::rwh::HasDisplayHandle + std::fmt::Debug + Send + Sync + 'static,
    {
        let existing = NATIVE.with_borrow(Weak::upgrade);
        #[cfg(windows)]
        if existing.is_none()
            && let Some(Ok(prepared)) = take_prewarm()
            && let Some((gpu, surface, config, times)) = Self::resume_prewarmed(
                prepared,
                &create_surface,
                &configure,
                &mut adapter_selected,
                phase,
            )?
        {
            NATIVE.with_borrow_mut(|slot| *slot = Rc::downgrade(&gpu));
            return Ok((gpu, surface, config, times));
        }
        let instance = match &existing {
            Some(gpu) => {
                gpu.check_device()?;
                gpu.instance.clone()
            }
            None => {
                let instance = Self::make_instance_with_display(display);
                phase("wgpu_instance");
                instance
            }
        };
        let surface = create_surface(&instance)?;
        phase("surface_created");
        if let Some(gpu) = existing {
            adapter_selected(&gpu.adapter_info())?;
            let config = configure(&surface, &gpu.adapter, &gpu.device)?;
            phase("surface_configured");
            return Ok((gpu, surface, config, CreationTimes::default()));
        }
        let adapter = Self::request_adapter(&instance, Some(&surface), false)?;
        adapter_selected(&adapter.get_info())?;
        phase("adapter");
        let mut times = CreationTimes::default();
        let (adapter, surface, parts, config, software_fallback) = match Self::open(
            &adapter, &surface, timestamps, &mut times, &configure, phase,
        ) {
            Ok((parts, config)) => (adapter, surface, parts, config, None),
            // Some drivers report a hardware adapter that then cannot create a device
            // or a swap chain. Software rendering (WARP on Windows, lavapipe on Linux)
            // draws on the CPU: slower, but the editor opens instead of failing.
            // Only this failure path pays for the second attempt.
            Err(hardware)
                if cfg!(any(windows, target_os = "linux"))
                    && adapter.get_info().device_type != wgpu::DeviceType::Cpu =>
            {
                let failed = format!("{}: {hardware}", adapter.get_info().name);
                let both = |software: String| format!("{failed}; software rendering: {software}");
                // A window has one swap chain: release the hardware attempt first.
                drop(surface);
                drop(adapter);
                let surface = create_surface(&instance)?;
                let software =
                    Self::request_adapter(&instance, Some(&surface), true).map_err(both)?;
                adapter_selected(&software.get_info())?;
                let (parts, config) = Self::open(
                    &software, &surface, timestamps, &mut times, &configure, phase,
                )
                .map_err(both)?;
                (software, surface, parts, config, Some(failed))
            }
            Err(error) => return Err(error),
        };
        let gpu = Rc::new(Self::new(
            instance,
            adapter,
            parts,
            Some(cache_dir),
            software_fallback,
            &mut times,
        ));
        phase("shader_module");
        NATIVE.with_borrow_mut(|slot| *slot = Rc::downgrade(&gpu));
        Ok((gpu, surface, config, times))
    }

    /// Device, queue and a configured surface on one adapter.
    fn open(
        adapter: &wgpu::Adapter,
        surface: &wgpu::Surface<'static>,
        timestamps: bool,
        times: &mut CreationTimes,
        configure: &impl Fn(
            &wgpu::Surface<'static>,
            &wgpu::Adapter,
            &wgpu::Device,
        ) -> Result<wgpu::SurfaceConfiguration, String>,
        phase: &mut impl FnMut(&'static str),
    ) -> Result<(DeviceParts, wgpu::SurfaceConfiguration), String> {
        let parts = DeviceParts::request(adapter, timestamps, times)?;
        phase("device_queue");
        let config = configure(surface, adapter, &parts.device)?;
        phase("surface_configured");
        Ok((parts, config))
    }

    pub(super) fn offscreen() -> Result<(Rc<Self>, CreationTimes), String> {
        // A headless-only client must not dictate the native adapter or disk
        // cache path in a process that has yet to open its first window.
        if let Some(gpu) = NATIVE
            .with_borrow(Weak::upgrade)
            .or_else(|| HEADLESS.with_borrow(Weak::upgrade))
        {
            gpu.check_device()?;
            return Ok((gpu, CreationTimes::default()));
        }
        let instance = Self::make_instance();
        let adapter = Self::request_adapter(&instance, None, false)?;
        let mut times = CreationTimes::default();
        let parts = DeviceParts::request(&adapter, false, &mut times)?;
        let gpu = Rc::new(Self::new(instance, adapter, parts, None, None, &mut times));
        HEADLESS.with_borrow_mut(|slot| *slot = Rc::downgrade(&gpu));
        Ok((gpu, times))
    }

    fn make_instance() -> wgpu::Instance {
        Self::make_instance_with_display(None::<NoDisplay>)
    }

    fn make_instance_with_display<D>(display: Option<D>) -> wgpu::Instance
    where
        D: wgpu::rwh::HasDisplayHandle + std::fmt::Debug + Send + Sync + 'static,
    {
        wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: BACKEND,
            // Nothing here draws or dispatches indirectly, so wgpu's validation of
            // indirect arguments never runs; it still built a compute pipeline and its
            // buffers with every device (about 0.2 MiB of footprint, headless).
            flags: wgpu::InstanceFlags::from_build_config()
                .difference(wgpu::InstanceFlags::VALIDATION_INDIRECT_CALL),
            display: display.map(|d| Box::new(d) as _),
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        })
    }

    fn request_adapter(
        instance: &wgpu::Instance,
        surface: Option<&wgpu::Surface<'static>>,
        software: bool,
    ) -> Result<wgpu::Adapter, String> {
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: surface,
            // wgpu ranks CPU adapters (WARP, lavapipe) behind hardware, keeping them
            // eligible when no hardware GPU exists. `software` explicitly forces the
            // CPU fallback after a broken hardware driver failed device/surface setup.
            force_fallback_adapter: software,
            ..Default::default()
        }))
        .map_err(|e| {
            if cfg!(windows) {
                format!("DX12 adapter (hardware or software): {e}")
            } else if cfg!(target_os = "linux") {
                format!("Linux Vulkan/GLES adapter (hardware or lavapipe software): {e}")
            } else {
                e.to_string()
            }
        })
    }

    fn new(
        instance: wgpu::Instance,
        adapter: wgpu::Adapter,
        parts: DeviceParts,
        cache_dir: Option<&Path>,
        software_fallback: Option<String>,
        times: &mut CreationTimes,
    ) -> Self {
        let DeviceParts {
            device,
            queue,
            has_queries,
            has_cache,
        } = parts;
        let objects = DeviceObjects::build(&device, &adapter, has_cache, cache_dir, times);
        Self::with_objects(
            instance,
            adapter,
            device,
            queue,
            has_queries,
            objects,
            None,
            software_fallback,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_objects(
        instance: wgpu::Instance,
        adapter: wgpu::Adapter,
        device: wgpu::Device,
        queue: wgpu::Queue,
        has_queries: bool,
        objects: DeviceObjects,
        prebuilt_pipeline: Option<(wgpu::TextureFormat, wgpu::RenderPipeline)>,
        software_fallback: Option<String>,
    ) -> Self {
        let lost = Arc::new(AtomicBool::new(false));
        let callback_flag = Arc::clone(&lost);
        device.set_device_lost_callback(move |_, _| callback_flag.store(true, Ordering::Release));
        let mut pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline> = HashMap::new();
        if let Some((format, pipeline)) = prebuilt_pipeline {
            pipelines.insert(format, pipeline);
        }
        let DeviceObjects {
            sampler,
            atlas_layout,
            screen_layout,
            shader,
            layout,
            cache,
            cache_path,
            cache_loaded_bytes,
        } = objects;
        Self {
            instance,
            device,
            queue,
            atlas: RefCell::new(GpuAtlas::new()),
            layouts: RefCell::new(LineLayoutCache::new(2048)),
            atlas_layout,
            screen_layout,
            sampler,
            adapter,
            shader,
            layout,
            pipelines: RefCell::new(pipelines),
            cache,
            cache_path,
            cache_loaded_bytes,
            has_queries,
            lost,
            software_fallback,
        }
    }

    /// Uses the worker-prepared device for this window's surface. Returns
    /// `Ok(None)` when the surface cannot be configured with it, so the caller
    /// can build a device the usual way (including the WARP fallback).
    #[cfg(windows)]
    fn resume_prewarmed(
        prepared: PreparedGpu,
        create_surface: &impl Fn(&wgpu::Instance) -> Result<wgpu::Surface<'static>, String>,
        configure: &impl Fn(
            &wgpu::Surface<'static>,
            &wgpu::Adapter,
            &wgpu::Device,
        ) -> Result<wgpu::SurfaceConfiguration, String>,
        adapter_selected: &mut impl FnMut(&wgpu::AdapterInfo) -> Result<(), String>,
        phase: &mut impl FnMut(&'static str),
    ) -> Result<Option<SurfaceContext>, String> {
        let PreparedGpu {
            instance,
            adapter,
            parts,
            objects,
            pipeline,
            times,
        } = prepared;
        phase("wgpu_instance");
        let surface = create_surface(&instance)?;
        phase("surface_created");
        let Ok(config) = configure(&surface, &adapter, &parts.device) else {
            return Ok(None);
        };
        adapter_selected(&adapter.get_info())?;
        phase("adapter");
        phase("device_queue");
        phase("surface_configured");
        let DeviceParts {
            device,
            queue,
            has_queries,
            ..
        } = parts;
        // `Renderer::from_hwnd` always configures a BGRA8 surface on Windows,
        // which is the format the prewarm worker compiled its pipeline for.
        let gpu = Rc::new(Self::with_objects(
            instance,
            adapter,
            device,
            queue,
            has_queries,
            objects,
            Some((wgpu::TextureFormat::Bgra8Unorm, pipeline)),
            None,
        ));
        phase("shader_module");
        Ok(Some((gpu, surface, config, times)))
    }

    pub(super) fn pipeline(
        &self,
        format: wgpu::TextureFormat,
        times: &mut CreationTimes,
    ) -> wgpu::RenderPipeline {
        self.pipelines
            .borrow_mut()
            .entry(format)
            .or_insert_with(|| {
                let start = Instant::now();
                let pipeline = create_editor_pipeline(
                    &self.device,
                    &self.shader,
                    &self.layout,
                    self.cache.as_ref(),
                    format,
                );
                times.pipeline_ms = ms(start.elapsed());
                pipeline
            })
            .clone()
    }

    pub(super) fn adapter_info(&self) -> wgpu::AdapterInfo {
        self.adapter.get_info()
    }

    pub(super) fn has_cache(&self) -> bool {
        self.cache.is_some()
    }

    pub(super) fn software_fallback(&self) -> Option<&str> {
        self.software_fallback.as_deref()
    }

    pub(super) fn trim_layouts(&self) {
        let mut layouts = self.layouts.borrow_mut();
        if !layouts.is_empty() {
            *layouts = LineLayoutCache::new(2048);
        }
    }

    pub(super) fn check_device(&self) -> Result<(), String> {
        if self.lost.load(Ordering::Acquire) {
            // Both native event loops already treat a renderer error as fatal.
            // Do not recover a single surface onto a different device.
            return Err(
                "shared rendering device lost; restart Velocity to redraw all windows".into(),
            );
        }
        Ok(())
    }

    pub(super) fn persist_pipeline_cache(&self) -> Result<(), String> {
        if let Some((bytes, path)) = self
            .cache
            .as_ref()
            .and_then(|c| c.get_data())
            .zip(self.cache_path.as_ref())
        {
            let parent = path.parent().ok_or("invalid cache path")?;
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            let temp = path.with_extension(format!("{}.tmp", std::process::id()));
            std::fs::write(&temp, bytes)
                .and_then(|()| std::fs::rename(&temp, path))
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

/// Device-owned objects that depend only on the adapter and device, never on
/// a window or surface format.
struct DeviceObjects {
    sampler: wgpu::Sampler,
    atlas_layout: wgpu::BindGroupLayout,
    screen_layout: wgpu::BindGroupLayout,
    shader: wgpu::ShaderModule,
    layout: wgpu::PipelineLayout,
    cache: Option<wgpu::PipelineCache>,
    cache_path: Option<PathBuf>,
    cache_loaded_bytes: usize,
}

impl DeviceObjects {
    fn build(
        device: &wgpu::Device,
        adapter: &wgpu::Adapter,
        has_cache: bool,
        cache_dir: Option<&Path>,
        times: &mut CreationTimes,
    ) -> Self {
        let cache_path = cache_dir.filter(|_| has_cache).map(|dir| {
            let info = adapter.get_info();
            let key = wgpu::util::pipeline_cache_key(&info).unwrap_or_else(|| {
                if cfg!(windows) {
                    "dx12"
                } else if cfg!(target_os = "linux") {
                    "vulkan"
                } else {
                    "metal"
                }
                .into()
            });
            dir.join(format!("{key}.bin"))
        });
        let cache_bytes = cache_path.as_ref().and_then(|p| {
            std::fs::metadata(p)
                .ok()
                .filter(|m| m.is_file() && m.len() <= 64 * 1024 * 1024)
                .and_then(|_| std::fs::read(p).ok())
        });
        let cache = has_cache.then(|| {
            // SAFETY: only get_data output is written here. wgpu validates the
            // adapter/version, and fallback rejects stale data.
            unsafe {
                device.create_pipeline_cache(&wgpu::PipelineCacheDescriptor {
                    label: Some("Velocity persisted PSO"),
                    data: cache_bytes.as_deref(),
                    fallback: true,
                })
            }
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("atlas linear clamp"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let atlas_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("glyph atlas"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2Array,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                // RGBA pages: color glyphs and images. Binding 0 holds R8 coverage.
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2Array,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let screen_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("viewport"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let start = Instant::now();
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Velocity instanced primitives"),
            source: wgpu::ShaderSource::Wgsl(include_str!("quads.wgsl").into()),
        });
        times.shader_ms = ms(start.elapsed());
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&atlas_layout), Some(&screen_layout)],
            immediate_size: 0,
        });
        Self {
            sampler,
            atlas_layout,
            screen_layout,
            shader,
            layout,
            cache,
            cache_path,
            cache_loaded_bytes: cache_bytes.as_ref().map_or(0, Vec::len),
        }
    }
}

fn create_editor_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    cache: Option<&wgpu::PipelineCache>,
    format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let attrs = wgpu::vertex_attr_array![0=>Float32x4,1=>Float32x4,2=>Float32x4,3=>Float32x4,4=>Float32x4,5=>Float32x4];
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("Velocity editor primitives"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: size_of::<Instance>() as u64,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &attrs,
            })],
        },
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache,
    })
}

/// A DX12 device, its layout objects and first render pipeline prepared on a
/// worker thread while the rest of startup loads. The first window's renderer
/// takes it on the UI thread.
#[cfg(windows)]
struct PreparedGpu {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    parts: DeviceParts,
    objects: DeviceObjects,
    pipeline: wgpu::RenderPipeline,
    times: CreationTimes,
}

#[cfg(windows)]
static PREWARM: std::sync::Mutex<Option<std::sync::mpsc::Receiver<Result<PreparedGpu, String>>>> =
    std::sync::Mutex::new(None);

/// Starts building the first window's device on a background thread. The
/// first [`GpuContext::for_surface`] call waits for and uses the result; if
/// anything fails, that call builds the device synchronously as before.
#[cfg(windows)]
pub(super) fn start_prewarm(cache_dir: &Path) {
    let dir = cache_dir.to_path_buf();
    let (sender, receiver) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("velocity-gpu-prewarm".into())
        .spawn(move || {
            let _ = sender.send(prepare_gpu(&dir));
        });
    if spawned.is_ok()
        && let Ok(mut slot) = PREWARM.lock()
    {
        *slot = Some(receiver);
    }
}

#[cfg(windows)]
fn take_prewarm() -> Option<Result<PreparedGpu, String>> {
    let receiver = PREWARM.lock().ok()?.take()?;
    Some(
        receiver
            .recv()
            .unwrap_or_else(|_| Err("GPU prewarm worker stopped".into())),
    )
}

/// Creates the DX12 device without a surface hint. On DX12 every adapter
/// accepts a window surface, so the adapter chosen here is the same one the
/// synchronous path selects; `resume_prewarmed` still configures the real
/// surface before committing to it.
#[cfg(windows)]
fn prepare_gpu(cache_dir: &Path) -> Result<PreparedGpu, String> {
    let instance = GpuContext::make_instance();
    let adapter = GpuContext::request_adapter(&instance, None, false)?;
    let mut times = CreationTimes::default();
    let parts = DeviceParts::request(&adapter, false, &mut times)?;
    let objects = DeviceObjects::build(
        &parts.device,
        &adapter,
        parts.has_cache,
        Some(cache_dir),
        &mut times,
    );
    let start = Instant::now();
    let pipeline = create_editor_pipeline(
        &parts.device,
        &objects.shader,
        &objects.layout,
        objects.cache.as_ref(),
        wgpu::TextureFormat::Bgra8Unorm,
    );
    times.pipeline_ms = ms(start.elapsed());
    Ok(PreparedGpu {
        instance,
        adapter,
        parts,
        objects,
        pipeline,
        times,
    })
}

#[derive(Debug)]
pub(super) struct NoDisplay;

impl wgpu::rwh::HasDisplayHandle for NoDisplay {
    fn display_handle(&self) -> Result<wgpu::rwh::DisplayHandle<'_>, wgpu::rwh::HandleError> {
        Err(wgpu::rwh::HandleError::Unavailable)
    }
}

struct DeviceParts {
    device: wgpu::Device,
    queue: wgpu::Queue,
    has_queries: bool,
    has_cache: bool,
}

impl DeviceParts {
    fn request(
        adapter: &wgpu::Adapter,
        timestamps: bool,
        times: &mut CreationTimes,
    ) -> Result<Self, String> {
        let available = adapter.features();
        let has_queries = timestamps && available.contains(wgpu::Features::TIMESTAMP_QUERY);
        let has_cache = available.contains(wgpu::Features::PIPELINE_CACHE);
        let mut features = wgpu::Features::empty();
        features.set(wgpu::Features::TIMESTAMP_QUERY, has_queries);
        features.set(wgpu::Features::PIPELINE_CACHE, has_cache);
        let start = Instant::now();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("Velocity renderer"),
            required_features: features,
            required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
            // wgpu's default already asks the DX12 allocator for 128 MiB device
            // blocks and 64 MiB host blocks. An editor's GPU resources are a few
            // MiB of atlas and a viewport-sized instance buffer, so the default
            // costs a few hundred MiB of commit on an integrated GPU for room
            // that never gets used. Smaller blocks grow only as needed; an even
            // finer Manual range measured worse, because each block carries its
            // own fixed cost.
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        }))
        .map_err(|e| e.to_string())?;
        times.device_ms = ms(start.elapsed());
        Ok(Self {
            device,
            queue,
            has_queries,
            has_cache,
        })
    }
}

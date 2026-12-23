use std::{
    env, fs,
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
};
use vel_config::{Value, json::Document};
use vel_snippet::SnippetFile;

#[path = "src/bundled_syntax.rs"]
mod bundled_syntax;
#[path = "build/dispatch.rs"]
mod dispatch;
#[path = "build/i18n.rs"]
mod i18n;

fn main() -> io::Result<()> {
    let root = Path::new("../../third_party/sublime-packages");
    // Velocity's own clean-room packages live in a separate root so that
    // scripts/sync-sublime-packages.sh (rsync --delete) never removes them.
    let extra_root = Path::new("../../third_party/velocity-packages");
    println!("cargo:rerun-if-changed={}", root.display());
    println!("cargo:rerun-if-changed={}", extra_root.display());
    println!("cargo:rerun-if-changed=src/bundled_syntax.rs");
    println!("cargo:rerun-if-changed=resources/Packages/Default/Find Results.sublime-syntax");
    let mut files = Vec::new();
    inventory(root, root, &mut files)?;
    if extra_root.is_dir() {
        inventory(extra_root, extra_root, &mut files)?;
    }
    // The runtime binary-searches these slash-separated resource IDs.
    files.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo OUT_DIR"));
    hybrid_crt();
    #[cfg(windows)]
    if env::var("TARGET").is_ok_and(|target| target == "x86_64-pc-windows-msvc") {
        windows_resources(&out)?;
    }
    dispatch::generate(&out)?;
    i18n::generate(&out)?;
    let index = fs::File::create(out.join("startup-syntaxes.bin"))?;
    // Context bodies in this index are already individually compressed and lazy.
    // The build and the legacy runtime loader use exactly the same corpus/linker.
    let roots: Vec<&Path> = [root, extra_root]
        .into_iter()
        .filter(|root| root.is_dir())
        .collect();
    if !roots.is_empty() {
        let set = vel_syntax::SyntaxSet::load_roots(&roots, &bundled_syntax::INTERNAL_SYNTAXES)
            .map_err(io::Error::other)?;
        let mut index = BufWriter::new(index);
        bincode::serialize_into(&mut index, &set).map_err(io::Error::other)?;
        index.flush()?;
    }
    let mut blobs = Vec::new();
    let mut deferred_defs = Vec::new();
    let mut entries = Vec::new();
    for (name, path) in files {
        if name.ends_with(".py") {
            entries.push(format!(
                "File {{ path: {name:?}, data: None, meta: Meta::None }},"
            ));
            continue;
        }
        let absolute = path.canonicalize()?;
        let raw = fs::read(&path)?;
        // Keep `.tmPreferences` (read during startup) and tiny files raw; compress
        // everything else into one packed blob decoded lazily per resource on first use.
        let data = if !name.ends_with(".tmPreferences") && raw.len() >= 512 {
            let compressed = vel_syntax::compress_bytes(&raw);
            if compressed.len() + 64 < raw.len() {
                let id = deferred_defs.len();
                let start = blobs.len();
                blobs.extend_from_slice(&compressed);
                let end = blobs.len();
                deferred_defs.push(format!(
                    "static BLOB_{id}: vel_config::resources::DeferredBytes = vel_config::resources::DeferredBytes::new(SHIPPED_BLOBS, {start}, {end}, decode_shipped);"
                ));
                format!("Some(Data::Deferred(&BLOB_{id}, || BLOB_{id}.get()))")
            } else {
                format!(
                    "Some(Data::Raw(include_bytes!({:?})))",
                    absolute.to_str().expect("UTF-8 corpus path")
                )
            }
        } else {
            format!(
                "Some(Data::Raw(include_bytes!({:?})))",
                absolute.to_str().expect("UTF-8 corpus path")
            )
        };
        let meta = if name.ends_with(".sublime-snippet") {
            let text = String::from_utf8(raw)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            match SnippetFile::parse(&text) {
                Ok(s) => format!(
                    "Meta::Snippet {{ scope: {:?}, trigger: {:?}, description: {:?} }}",
                    s.scope, s.tab_trigger, s.description
                ),
                Err(e) => format!("Meta::Invalid({:?})", e.to_string()),
            }
        } else if name.ends_with(".sublime-completions") || name.ends_with(".sublime-settings") {
            let text = String::from_utf8(raw)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            match Document::parse(&text) {
                Ok(doc) if name.ends_with(".sublime-completions") => {
                    let parent = doc.value["scope"].as_str().unwrap_or("");
                    let mut scopes = vec![parent];
                    if let Some(items) = doc.value["completions"].as_array() {
                        scopes.extend(items.iter().filter_map(|entry| entry["scope"].as_str()));
                    }
                    scopes.sort_unstable();
                    scopes.dedup();
                    format!("Meta::Completion(&{scopes:?})")
                }
                Ok(doc) => match doc.value["extensions"].as_array() {
                    Some(items) => {
                        let values = items.iter().filter_map(Value::as_str).collect::<Vec<_>>();
                        format!("Meta::Extensions(&{values:?})")
                    }
                    None => "Meta::None".into(),
                },
                Err(e) => format!("Meta::Invalid({e:?})"),
            }
        } else {
            "Meta::None".into()
        };
        entries.push(format!(
            "File {{ path: {name:?}, data: {data}, meta: {meta} }},"
        ));
    }
    if !deferred_defs.is_empty() {
        fs::write(out.join("shipped-blobs.bin"), &blobs)?;
    }
    let mut out = BufWriter::new(fs::File::create(out.join("shipped.rs"))?);
    if !deferred_defs.is_empty() {
        writeln!(
            out,
            "static SHIPPED_BLOBS: &[u8] = include_bytes!(\"shipped-blobs.bin\");"
        )?;
        for def in deferred_defs {
            writeln!(out, "{def}")?;
        }
    }
    writeln!(out, "static SHIPPED: &[File] = &[")?;
    for entry in entries {
        writeln!(out, "{entry}")?;
    }
    writeln!(out, "];")?;
    out.flush()
}

// Native MSVC builds have the SDK resource compiler; cargo check from another
// host does not link binaries and must not require an SDK.
#[cfg(windows)]
fn windows_resources(out: &Path) -> io::Result<()> {
    use std::process::Command;
    let version = env!("CARGO_PKG_VERSION");
    let numeric = format!(
        "{},{},{},0",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH")
    );
    let packaging = Path::new("packaging").canonicalize()?;
    let icon = packaging.join("velocity.ico");
    let source = packaging.join("velocity.rc");
    println!("cargo:rerun-if-changed=packaging/velocity.ico");
    println!("cargo:rerun-if-changed=packaging/velocity.rc");
    println!("cargo:rerun-if-changed=packaging/velocity.manifest");
    let template = fs::read_to_string(source)?;
    for (bin, subsystem) in [
        ("velocity", "Velocity editor"),
        ("vel", "Velocity console client"),
    ] {
        let rc = out.join(format!("{bin}.rc"));
        let res = out.join(format!("{bin}.res"));
        let script = template
            .replace("@VERSION@", version)
            .replace("@VERSION_COMMAS@", &numeric)
            .replace("@EXE@", bin)
            .replace("@DESCRIPTION@", subsystem);
        // Use the working directory and /I for paths with spaces or non-ASCII.
        fs::write(&rc, script)?;
        let mut compiler = find_msvc_tools::find("x86_64-pc-windows-msvc", "rc.exe")
            .unwrap_or_else(|| Command::new("rc.exe"));
        let status = compiler
            .current_dir(packaging.as_path())
            .arg("/nologo")
            .arg("/I")
            .arg(icon.parent().expect("icon directory"))
            .arg("/fo")
            .arg(&res)
            .arg(&rc)
            .status()?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "rc.exe failed to compile {bin}: {status}"
            )));
        }
        println!("cargo:rustc-link-arg-bin={bin}={}", res.display());
    }
    Ok(())
}

/// With crt-static (see .cargo/config.toml) the Visual C++ runtime is linked into
/// the executables, so they no longer need VCRUNTIME140.dll. The Universal CRT is
/// part of Windows 10, so swap its static library back for the system DLL: the
/// binaries stay small and share ucrtbase.dll with every other process.
/// https://learn.microsoft.com/en-us/cpp/c-runtime-library/crt-library-features
fn hybrid_crt() {
    let msvc = env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|env| env == "msvc");
    let crt_static = env::var("CARGO_CFG_TARGET_FEATURE")
        .is_ok_and(|features| features.split(',').any(|feature| feature == "crt-static"));
    if msvc && crt_static {
        for arg in ["/NODEFAULTLIB:libucrt.lib", "/DEFAULTLIB:ucrt.lib"] {
            println!("cargo:rustc-link-arg={arg}");
        }
    }
}

fn inventory(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> io::Result<()> {
    if dir == root && !dir.is_dir() {
        // Source archives without the submodule retain the existing syntax-loader error.
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Clean-room boundary: only public language resources, never Sublime's
        // Default package, shipped UI resources, or the content of Python plugins.
        if name.starts_with('.') || (dir == root && name == "Default") {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() {
            inventory(root, &entry.path(), out)?;
        } else if kind.is_file()
            && [
                ".sublime-settings",
                ".sublime-build",
                ".sublime-snippet",
                ".sublime-completions",
                ".sublime-syntax",
                ".sublime-macro",
                ".sublime-keymap",
                ".tmLanguage",
                ".tmLanguage.json",
                ".tmPreferences",
                ".py",
            ]
            .iter()
            .any(|ext| name.ends_with(ext))
        {
            let path = entry.path();
            let relative = path.strip_prefix(root).expect("inventory relative path");
            let name = format!("Packages/{}", vel_config::paths::slash_separated(relative));
            out.push((name, path));
        }
    }
    Ok(())
}

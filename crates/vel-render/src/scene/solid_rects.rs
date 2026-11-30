use super::SolidRect;
use std::{
    cell::RefCell,
    fmt, mem,
    ops::{Deref, DerefMut},
};

const MAX_SPARE_RECTS: usize = (1024 * 1024) / size_of::<SolidRect>();

thread_local! {
    // One spare per rendering thread, not one per open tab or split.
    static MINIMAP_SPARE: RefCell<Vec<SolidRect>> = const { RefCell::new(Vec::new()) };
}

/// A frame-owned list of solid rectangles. Only minimap lists borrow a spare.
#[derive(Default)]
pub struct SolidRects {
    items: Vec<SolidRect>,
    recycle: bool,
}

impl SolidRects {
    /// Takes the spare for a minimap frame. It returns when the scene is dropped.
    pub fn minimap() -> Self {
        Self {
            items: MINIMAP_SPARE
                .try_with(|spare| spare.take())
                .unwrap_or_default(),
            recycle: true,
        }
    }

    /// Releases the unused minimap buffer on the current rendering thread.
    pub fn trim_minimap_spare() {
        let _ = MINIMAP_SPARE.try_with(|spare| drop(spare.take()));
    }
}

impl Drop for SolidRects {
    fn drop(&mut self) {
        let capacity = self.items.capacity();
        if self.recycle && (1..=MAX_SPARE_RECTS).contains(&capacity) {
            let _ = MINIMAP_SPARE.try_with(|spare| {
                let mut spare = spare.borrow_mut();
                if spare.capacity() < capacity {
                    self.items.clear();
                    mem::swap(&mut self.items, &mut *spare);
                }
            });
        }
    }
}

impl From<Vec<SolidRect>> for SolidRects {
    fn from(items: Vec<SolidRect>) -> Self {
        Self {
            items,
            recycle: false,
        }
    }
}

impl Clone for SolidRects {
    fn clone(&self) -> Self {
        self.items.clone().into()
    }
}

impl fmt::Debug for SolidRects {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.items.fmt(f)
    }
}

impl Deref for SolidRects {
    type Target = Vec<SolidRect>;

    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

impl DerefMut for SolidRects {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.items
    }
}

impl IntoIterator for SolidRects {
    type Item = SolidRect;
    type IntoIter = std::vec::IntoIter<SolidRect>;

    fn into_iter(mut self) -> Self::IntoIter {
        mem::take(&mut self.items).into_iter()
    }
}

impl<'a> IntoIterator for &'a SolidRects {
    type Item = &'a SolidRect;
    type IntoIter = std::slice::Iter<'a, SolidRect>;

    fn into_iter(self) -> Self::IntoIter {
        self.items.iter()
    }
}

impl<'a> IntoIterator for &'a mut SolidRects {
    type Item = &'a mut SolidRect;
    type IntoIter = std::slice::IterMut<'a, SolidRect>;

    fn into_iter(self) -> Self::IntoIter {
        self.items.iter_mut()
    }
}

#[cfg(test)]
#[test]
fn minimap_spare_reuses_one_bounded_buffer_without_aliasing_frames() {
    SolidRects::trim_minimap_spare();
    let mut first = SolidRects::minimap();
    first.reserve_exact(8192);
    first.push(SolidRect::outline(
        Default::default(),
        Default::default(),
        [1.; 4],
    ));
    let address = first.as_ptr();
    assert_eq!(SolidRects::minimap().capacity(), 0);
    assert_eq!(first.len(), 1);
    drop(first);

    let mut next = SolidRects::minimap();
    assert!(next.is_empty());
    assert_eq!(next.as_ptr(), address);
    next.reserve_exact(MAX_SPARE_RECTS + 1);
    drop(next);
    assert_eq!(SolidRects::minimap().capacity(), 0);

    let mut small = SolidRects::minimap();
    small.reserve_exact(32);
    drop(small);
    SolidRects::trim_minimap_spare();
    assert_eq!(SolidRects::minimap().capacity(), 0);
}

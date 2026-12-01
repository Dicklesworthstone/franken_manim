//! Bounded engine-local cache of glyph ink at the origin. A placed glyph's
//! colour, source span and baseline position do not change its outline.
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, PoisonError};

use fmd_math::{Engine, Layout, MathError, PathContour, PathSeg, PlacedGlyph, paths};

const SLOTS: usize = 128;
const MAX_SLOT_BYTES: usize = 32 * 1024;

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
struct Key {
    face: fmd_math::FaceId,
    gid: u16,
    size: u64,
}

struct CachedGlyph {
    key: Key,
    contours: Arc<[PathContour]>,
}

pub(crate) struct GlyphOutlines {
    slots: Box<[Mutex<Option<CachedGlyph>>]>,
}

impl Default for GlyphOutlines {
    fn default() -> Self {
        Self {
            slots: (0..SLOTS).map(|_| Mutex::new(None)).collect(),
        }
    }
}

impl GlyphOutlines {
    pub(crate) fn resolve(
        &self,
        engine: &Engine,
        glyph: &PlacedGlyph,
    ) -> Result<Vec<PathContour>, MathError> {
        let key = Key {
            face: glyph.face,
            gid: glyph.gid,
            size: glyph.size.to_bits(),
        };
        let mut hash = DefaultHasher::new();
        key.hash(&mut hash);
        let slot = &self.slots[hash.finish() as usize % SLOTS];
        let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(hit) = guard.as_ref().filter(|entry| entry.key == key) {
            let contours = Arc::clone(&hit.contours);
            drop(guard);
            return Ok(place(contours.to_vec(), glyph));
        }

        // The pinned resolver computes position + coordinate * scale. At
        // negative zero it preserves even the sign of a scaled zero. Adding
        // the real position below therefore uses exactly the original operands.
        let origin = PlacedGlyph {
            x: -0.0,
            y: -0.0,
            ..glyph.clone()
        };
        let contours = paths::resolve_paths(
            engine,
            &Layout {
                glyphs: vec![origin],
                ..Layout::default()
            },
        )?;
        let bytes = contours.len() * size_of::<PathContour>()
            + contours
                .iter()
                .map(|c| c.segments.capacity() * size_of::<PathSeg>())
                .sum::<usize>();
        if bytes > MAX_SLOT_BYTES {
            drop(guard);
            return Ok(place(contours, glyph));
        }
        let contours: Arc<[PathContour]> = contours.into();
        *guard = Some(CachedGlyph {
            key,
            contours: Arc::clone(&contours),
        });
        drop(guard);
        Ok(place(contours.to_vec(), glyph))
    }
}

fn place(mut contours: Vec<PathContour>, glyph: &PlacedGlyph) -> Vec<PathContour> {
    let translate = |point: &mut (f64, f64)| {
        point.0 += glyph.x;
        point.1 += glyph.y;
    };
    for contour in &mut contours {
        translate(&mut contour.start);
        for segment in &mut contour.segments {
            match segment {
                PathSeg::Line { to } => translate(to),
                PathSeg::Quad { ctrl, to } => {
                    translate(ctrl);
                    translate(to);
                }
            }
        }
    }
    contours
}

#[cfg(test)]
mod tests {
    use super::*;

    // Check signed zeros as well as all other coordinates: the geometry is
    // consumed by the certified renderer and its content-addressed caches.
    fn points(contours: &[PathContour]) -> Vec<(u64, u64)> {
        let mut points = Vec::new();
        let mut push = |(x, y): (f64, f64)| points.push((x.to_bits(), y.to_bits()));
        for contour in contours {
            push(contour.start);
            for segment in &contour.segments {
                match *segment {
                    PathSeg::Line { to } => push(to),
                    PathSeg::Quad { ctrl, to } => {
                        push(ctrl);
                        push(to);
                    }
                }
            }
        }
        points
    }

    #[test]
    fn cached_ink_matches_pinned_resolver_for_each_face_size_and_position() {
        let engine = Engine::bundled().unwrap();
        let cache = GlyphOutlines::default();
        let layout = engine
            .typeset(
                r"xx+\frac{x_i}{\sqrt{x}}+\mathbb{R}+\text{Text}",
                fmd_math::Style::Display,
            )
            .unwrap();
        assert!(!layout.glyphs.is_empty());
        for mut glyph in layout.glyphs {
            for (x, y, size) in [
                (glyph.x, glyph.y, glyph.size),
                (-0., 0., 0.7),
                (0., -0., 1.),
                (3.5, -2.25, 0.5),
            ] {
                (glyph.x, glyph.y, glyph.size) = (x, y, size);
                let expected = paths::resolve_paths(
                    &engine,
                    &Layout {
                        glyphs: vec![glyph.clone()],
                        ..Layout::default()
                    },
                )
                .unwrap();
                for _ in 0..2 {
                    let actual = cache.resolve(&engine, &glyph).unwrap();
                    assert_eq!(actual, expected);
                    assert_eq!(points(&actual), points(&expected));
                }
            }
        }
    }
}

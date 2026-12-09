//! Animated GIF playback on Choreo's scene clock.
use std::sync::Arc;

use fmn_anim::{
    AnimConfig, AnimError, ClockError, FrameDuration, RateFunc, RationalTime, UpdateFromFunc,
};
use fmn_core::rate::CatalogRate;
use fmn_mobject::{ImageColorSpace, ImageResource, ImageSampler, Mob, RenderPrimitive, Stage};

use super::{ImageError, ImageMobject};

/// Resource ceilings for animated image input. Callers can tighten any of the
/// standard playback limits, including the sum of all composited screen pixels.
#[derive(Clone, Copy, Debug)]
pub struct GifPlaybackLimits {
    /// Maximum length of the encoded file.
    pub max_input_bytes: u64,
    /// Maximum logical-screen pixels in any one frame.
    pub max_pixels: u64,
    /// Maximum number of composited frames.
    pub max_frames: usize,
    /// Maximum logical-screen pixels summed over all frames.
    pub max_total_pixels: u64,
}

impl Default for GifPlaybackLimits {
    fn default() -> Self {
        Self {
            max_input_bytes: 64 * 1024 * 1024,
            max_pixels: 16 * 1024 * 1024,
            max_frames: 4096,
            max_total_pixels: 32 * 1024 * 1024,
        }
    }
}

/// A decoded GIF clip. Clones and concurrent plays share its immutable frames.
///
/// Add `clip.first_image()` to the stage or bind the animation to an existing
/// image quad. Its geometry, UVs, opacity and position survive frame changes.
///
/// ```
/// # use fmn_library::GifPlayback;
/// # use fmn_mobject::Stage;
/// # fn example(bytes: &[u8], stage: &mut Stage) -> Result<(), Box<dyn std::error::Error>> {
/// let clip = GifPlayback::from_bytes(bytes)?.with_cycles(2)?;
/// let image = stage.add(clip.first_image().with_height(3.0));
/// let animation = clip.play_on(stage, image)?;
/// // Supply `animation` to the scene that owns this stage.
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct GifPlayback {
    // Exclusive end tick and the composited display resource for each frame.
    frames: Arc<[(u64, ImageResource)]>,
    cycles: u32,
}

impl GifPlayback {
    /// Decode one complete GIF with the same bounds as the Python front door
    /// (64 MiB encoded, 16M pixels per frame, 32M pixels overall, 4096 frames).
    /// Finite repeat counts add passes. An infinite loop defaults to one pass.
    ///
    /// # Errors
    /// A malformed or over-budget GIF is refused before a clip is returned.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ImageError> {
        Self::from_bytes_with_limits(bytes, GifPlaybackLimits::default())
    }

    /// Apply tighter input or playback budgets before decoding. Values above
    /// the standard playback ceilings retain the standard ceiling.
    ///
    /// # Errors
    /// Refuses under the same conditions as [`Self::from_bytes`].
    pub fn from_bytes_with_limits(
        bytes: &[u8],
        limits: GifPlaybackLimits,
    ) -> Result<Self, ImageError> {
        let ceiling = GifPlaybackLimits::default();
        let decoded = fmn_codec::decode_gif_animation(
            bytes,
            limits.max_input_bytes.min(ceiling.max_input_bytes),
            limits.max_pixels.min(ceiling.max_pixels),
            limits.max_frames.min(ceiling.max_frames),
            limits.max_total_pixels.min(ceiling.max_total_pixels),
        )
        .map_err(ImageError::Gif)?;
        let mut ticks = 0;
        let mut frames = Vec::with_capacity(decoded.frames.len());
        for frame in decoded.frames {
            ticks += u64::from(frame.delay_cs.max(1));
            let image = ImageResource::rgba8(
                decoded.width,
                decoded.height,
                frame.rgba,
                ImageColorSpace::Srgb,
                ImageSampler::default(),
            )
            .map_err(ImageError::Resource)?;
            frames.push((ticks, image));
        }
        Ok(Self {
            frames: frames.into(),
            cycles: u32::from(decoded.repeat_count.unwrap_or(0)) + 1,
        })
    }

    /// Override the number of complete passes, including the first.
    ///
    /// # Errors
    /// Accepts 1 through 65,536 passes.
    pub fn with_cycles(mut self, cycles: u32) -> Result<Self, AnimError> {
        if !(1..=65_536).contains(&cycles) {
            return Err(AnimError::InvalidOverrideArgument(
                "GIF cycles must be in [1, 65536]",
            ));
        }
        self.cycles = cycles;
        Ok(self)
    }

    /// A detached image quad with the logical screen's aspect ratio.
    #[must_use]
    pub fn first_image(&self) -> ImageMobject {
        ImageMobject::from_single_resource(self.frames[0].1.clone())
    }

    /// Number of composited images in one pass.
    #[must_use]
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }

    /// One immutable composited texture by encoded index.
    #[must_use]
    pub fn frame(&self, index: usize) -> Option<&ImageResource> {
        self.frames.get(index).map(|(_, image)| image)
    }

    /// Sample this clip at an elapsed scene time without starting an animation.
    /// Every delay occupies at least one centisecond, just as in `play_on`.
    /// After the configured plays end, the final picture remains selected.
    /// Sampling uses the clip's authored time. Timing overrides passed to a
    /// scene animation affect that animation's playback.
    /// The returned descriptor can be cloned into `Stage::set_image_resource`
    /// without decoding or copying the underlying pixels.
    ///
    /// # Errors
    /// Refuses a zero frame rate or a negative elapsed frame count.
    pub fn resource_at(&self, time: RationalTime) -> Result<&ImageResource, ClockError> {
        if time.fps() == 0 {
            return Err(ClockError::ZeroFps);
        }
        let frames = u64::try_from(time.frames()).map_err(|_| ClockError::NegativeFrameAdvance)?;
        let tick = u128::from(frames) * 100 / u128::from(time.fps());
        let period = self.period();
        if tick >= u128::from(period) * u128::from(self.cycles) {
            return Ok(&self.frames[self.frames.len() - 1].1);
        }
        Ok(self.at_cycle_tick(tick % u128::from(period)))
    }

    fn at_cycle_tick(&self, tick: u128) -> &ImageResource {
        &self.frames[self
            .frames
            .partition_point(|(end, _)| u128::from(*end) <= tick)]
        .1
    }

    fn period(&self) -> u64 {
        self.frames[self.frames.len() - 1].0
    }

    /// Total authored duration in seconds before animation timing overrides.
    #[must_use]
    pub fn duration(&self) -> f64 {
        (self.period() * u64::from(self.cycles)) as f64 / 100.0
    }

    fn sample(&self, alpha: f64) -> &ImageResource {
        if alpha >= 1.0 {
            return &self.frames[self.frames.len() - 1].1;
        }
        let total = (self.period() * u64::from(self.cycles)) as f64;
        let value = alpha.max(0.0);
        // Compare in alpha space to keep exact authored frame boundaries stable
        // when value * total rounds on the other side of an integer.
        let nearest = (value * total).round();
        let tick = if value >= nearest / total {
            nearest
        } else {
            nearest - 1.0
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let within_cycle = tick as u64 % self.period();
        self.at_cycle_tick(u128::from(within_cycle))
    }

    /// Bind this clip to a live image quad on the ordinary animation lifecycle.
    /// The returned animation uses linear timing and holds the final picture.
    ///
    /// # Errors
    /// A stale handle or a target with a different render primitive is refused.
    pub fn play_on(&self, stage: &Stage, image: Mob) -> Result<UpdateFromFunc, AnimError> {
        let validate = |stage: &Stage, image: Mob| {
            let entry = stage.get(image).ok_or(AnimError::StaleHandle(image))?;
            if entry.render_primitive() != RenderPrimitive::ImageQuad {
                return Err(AnimError::InvalidOverrideArgument(
                    "GIF playback requires an image quad",
                ));
            }
            Ok(())
        };
        validate(stage, image)?;
        // The scene takes the exact ceiling of binary seconds on its grid.
        // If division rounded up, a nominal 20-centisecond clip would gain
        // a 21st frame at 100 fps. Keep the schedule on the encoded side.
        let seconds = self.duration();
        let represented_ticks = FrameDuration::new(seconds, 100)
            .and_then(|duration| duration.n_frames())
            .map_err(AnimError::Clock)?;
        let run_time = if represented_ticks.unsigned_abs() > self.period() * u64::from(self.cycles)
        {
            seconds.next_down()
        } else {
            seconds
        };
        let clip = self.clone();
        Ok(
            UpdateFromFunc::try_new_alpha(image, move |stage, image, alpha| {
                validate(stage, image)?;
                stage.set_image_resource(image, Some(clip.sample(alpha).clone()))?;
                Ok(())
            })
            .with_config(AnimConfig {
                run_time,
                rate_func: RateFunc::Catalog(CatalogRate::Linear),
                name: "GifPlayback".into(),
                ..AnimConfig::default()
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fmn_anim::Animation;

    const RED: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];

    #[test]
    fn scene_clock_replays_on_the_same_transformed_quad() {
        let bytes =
            fmn_codec::gif::encode_gif(1, 1, &[&RED, &GREEN, &BLUE], (30, 1), true).unwrap();
        let clip = GifPlayback::from_bytes(&bytes).unwrap();
        assert_eq!(clip.duration(), 0.10);
        let clip = clip.with_cycles(2).unwrap();
        let mut stage = Stage::new();
        let image = stage.add(clip.first_image().with_height(3.0).with_opacity(0.5));
        stage.shift(image, [1.0, 2.0, 0.0]);
        let points = stage.get_points(image).unwrap();
        let mut animation = clip.play_on(&stage, image).unwrap();
        animation.begin(&mut stage).unwrap();
        assert_eq!(animation.state().config.run_time, 0.20_f64.next_down());
        // At 30 fps the native encoder emits 3,4,3 centisecond display times.
        for (alpha, color) in [
            (0., RED),
            (0.15, GREEN),
            (0.35, BLUE),
            (0.5, RED),
            (0.65, GREEN),
            (0.5, RED),
        ] {
            animation.interpolate(&mut stage, alpha);
            assert!(animation.deferred_error().is_none());
            assert_eq!(
                stage.get(image).unwrap().image_resource().unwrap().pixels(),
                color
            );
        }
        animation.finish(&mut stage);
        assert_eq!(
            stage.get(image).unwrap().image_resource().unwrap().pixels(),
            BLUE
        );
        assert_eq!(stage.get_points(image).unwrap(), points);
    }

    #[test]
    fn invalid_source_cycles_and_target_leave_stage_intact() {
        let bytes = fmn_codec::gif::encode_gif(1, 1, &[&RED], (10, 1), false).unwrap();
        let clip = GifPlayback::from_bytes(&bytes).unwrap();
        assert!(GifPlayback::from_bytes(&bytes[..bytes.len() - 1]).is_err());
        assert!(clip.clone().with_cycles(0).is_err());
        assert!(clip.clone().with_cycles(65537).is_err());
        let mut stage = Stage::new();
        let other = stage.add(fmn_mobject::Mobject::default());
        assert!(clip.play_on(&stage, other).is_err());
        let image = stage.add(clip.first_image());
        assert!(matches!(
            clip.play_on(&Stage::new(), image),
            Err(AnimError::StaleHandle(_))
        ));
    }
}

//! Complex native readouts and matrices survive animation, recording and output.

use std::path::Path;
use std::sync::Arc;

use fmn::library::TexSpanBinding;
use fmn::library::numbers::{add_decimal_for_value_animation, change_decimal_to_value};
use fmn::prelude::*;
use fmn::rendering::render_bundle_with_fs;
use fmn_codec::{PngLimits, decode_png};
use fmn_platform::fs::{FileSystem, VirtualFs};
use fmn_scene::{BundleSegmentKind, TimelineBundle};

const FRAMES: u64 = 5;

struct ComplexReadouts;

impl SceneConstruct for ComplexReadouts {
    fn construct(&mut self, stage: &mut Stage<'_>) -> fmn::Result<()> {
        let book = FontBook::bundled().map_err(fmn::library::TextMobjectError::Text)?;
        let decimal = DecimalNumber::new((-4.0, 2.0))
            .num_decimal_places(1)
            .font_size(64.0)
            .build(&book)?;
        let readout = add_decimal_for_value_animation(stage.arena_mut(), &decimal, &book)?;
        stage.add_to_scene(readout)?;
        stage.move_to(readout, [-2.5, 1.2, 0.0], LEFT);
        stage.set_fill(readout, Some(BLUE), Some(1.0), None, true);

        let matrix = DecimalMatrix::new(vec![
            vec![(1.0, 2.0), (0.0, -3.0)],
            vec![(4.0, 0.0), (-5.0, 6.0)],
        ])
        .num_decimal_places(0)
        .font_size(36.0)
        .build(stage.tex_engine()?, &book)?
        .set_column_colors(&[YELLOW, GREEN]);
        let matrix = stage.add(matrix)?;
        stage.move_to(matrix, [0.0, -0.65, 0.0], ORIGIN);

        let formula = Tex::new("z=-4.0+2.0i")
            .font_size(36.0)
            .build(stage.tex_engine()?)?;
        let spans = formula.span_map();
        let formula = stage.add(formula)?;
        stage.move_to(formula, [0.0, 0.5, 0.0], ORIGIN);
        stage.set_fill(formula, Some(RED), Some(1.0), None, true);
        let mut binding = TexSpanBinding::new(stage.arena(), formula, spans)?;
        let (slot, slot_decimal) = binding
            .make_value_changeable(
                stage.arena_mut(),
                "-4.0+2.0i",
                0,
                DecimalNumber::new((-4.0, 2.0))
                    .num_decimal_places(1)
                    .font_size(36.0),
                &book,
            )?
            .into_parts();
        assert_eq!(binding.span_map().source.as_ref(), r"z=\decimalmob");
        assert_eq!(stage.arena().get(slot).unwrap().submobjects().len(), 9);
        let slot_anchor = stage.arena().get_bounding_box_point(slot, LEFT);
        let fixed_ink = stage
            .arena()
            .get(formula)
            .unwrap()
            .submobjects()
            .iter()
            .copied()
            .filter(|&mob| mob != slot)
            .map(|mob| (mob, stage.arena().get_points(mob).unwrap()))
            .collect::<Vec<_>>();

        // At eight frames/second this emits alpha 0, 1/4, 1/2 and 3/4.
        // The middle sample hides both zero components into a single real
        // zero. The following wait captures the fully regenerated endpoint.
        stage.play((
            change_decimal_to_value(readout, decimal, book.clone(), (4.0, -2.0))?.with_config(
                AnimConfig {
                    run_time: 0.5,
                    rate_func: RateFunc::linear(),
                    ..AnimConfig::default()
                },
            ),
            change_decimal_to_value(slot, slot_decimal, book, (4.0, -2.0))?.with_config(
                AnimConfig {
                    run_time: 0.5,
                    rate_func: RateFunc::linear(),
                    ..AnimConfig::default()
                },
            ),
        ))?;
        assert_eq!(stage.arena().get(slot).unwrap().submobjects().len(), 8);
        assert_eq!(
            binding.occurrences(stage.arena(), r"\decimalmob")?,
            vec![vec![slot]],
            "regenerated formula glyphs retain the source-owned slot handle"
        );
        for (actual, expected) in stage
            .arena()
            .get_bounding_box_point(slot, LEFT)
            .into_iter()
            .zip(slot_anchor)
        {
            assert!((actual - expected).abs() < 2e-6);
        }
        for (mob, points) in fixed_ink {
            assert_eq!(stage.arena().get_points(mob).unwrap(), points);
        }
        for edge in [LEFT, RIGHT, UP, DOWN] {
            let point = stage.arena().get_bounding_box_point(formula, edge);
            assert!((-3.0..3.0).contains(&point[0]));
            assert!((-2.0..2.0).contains(&point[1]));
        }
        stage.wait_frames(1)?;
        Ok(())
    }
}

fn render_options(path: &str, config: &Config, threads: u32) -> Result<RenderOptions, String> {
    let mut options = RenderOptions::new(path).map_err(|error| error.to_string())?;
    options.config = config.clone();
    options.config.render.threads = ThreadPolicy::Fixed(threads);
    options.frames_in_flight = 2;
    options.typeset_cache = false;
    Ok(options)
}

fn read_frames(fs: &VirtualFs, path: &str, report: RenderReport) -> Result<Vec<Vec<u8>>, String> {
    let pipeline = report
        .frame_pipeline
        .ok_or("complex readout render omitted its frame pipeline")?;
    if report.artifact.frame_count != FRAMES
        || report.scene.time.frames() != FRAMES
        || pipeline.submitted != FRAMES
        || pipeline.emitted != FRAMES
        || pipeline.outstanding_slots != 0
        || pipeline.max_in_flight > 2
    {
        return Err(format!(
            "complex readout lost frame timing or ordered publication: {pipeline:?}"
        ));
    }
    (0..FRAMES)
        .map(|frame| {
            fs.read(&Path::new(path).join(format!("frame_{frame:06}.png")))
                .map_err(|error| error.to_string())
        })
        .collect()
}

pub struct Witness {
    pub first: Vec<u8>,
    pub last: Vec<u8>,
    pub frames: u64,
}

/// Run the real native animation and compact FMTL replay through certified PNG
/// output at 1/4/16 workers. Every intermediate frame must be byte-identical.
pub fn verify() -> Result<Witness, String> {
    let mut options = BundleExportOptions::compact().map_err(|error| error.to_string())?;
    options.config.camera.resolution = (144, 96);
    options.config.camera.fps = 8;
    options.config.camera.background_opacity = 0.0;
    options.config.sizes.frame_height = 4.0;
    options.config.determinism.mode = DeterminismMode::Certified;
    options.config.render.threads = ThreadPolicy::Fixed(1);
    let config = options.config.clone();
    let export = export_bundle_bytes(&mut ComplexReadouts, options)
        .map_err(|error| format!("complex readout compact export: {error}"))?;
    let bundle = TimelineBundle::from_bytes(&export.bundle.bytes)
        .map_err(|error| format!("complex readout production FMTL decode: {error}"))?;
    if u64::from(bundle.frame_count()) != FRAMES
        || export.scene.time.frames() != FRAMES
        || bundle.segment_kind(0) != Some(BundleSegmentKind::CompactRecorded)
    {
        return Err("complex readout export lost its compact frames or clock".into());
    }

    let fs = Arc::new(VirtualFs::new());
    let mut expected = None;
    let mut frames = 0;
    for threads in [1, 4, 16] {
        let direct_path = format!("/complex-direct-{threads}");
        let direct = render_with_fs(
            &mut ComplexReadouts,
            render_options(&direct_path, &config, threads)?,
            fs.clone(),
        )
        .map_err(|error| format!("complex readout direct render: {error}"))?;
        let direct = read_frames(&fs, &direct_path, direct)?;
        let replay_path = format!("/complex-replay-{threads}");
        let replay = render_bundle_with_fs(
            &export.bundle.bytes,
            render_options(&replay_path, &config, threads)?,
            fs.clone(),
        )
        .map_err(|error| format!("complex readout compact replay: {error}"))?;
        let replay = read_frames(&fs, &replay_path, replay)?;
        if direct != replay {
            return Err(format!(
                "complex readout direct and compact replay differ at {threads} workers"
            ));
        }
        match &expected {
            Some(expected) if &direct != expected => {
                return Err(format!(
                    "complex readout certified frames differ at {threads} workers"
                ));
            }
            None => expected = Some(direct),
            Some(_) => {}
        }
        frames += 2 * FRAMES;
    }
    let expected = expected.ok_or("complex readout rendered no frames")?;
    let mut formula_frames = Vec::with_capacity(expected.len());
    for (sample, png) in expected.iter().enumerate() {
        let decoded = decode_png(png, &PngLimits::default())
            .map_err(|error| format!("complex readout PNG sample {sample}: {error}"))?;
        if decoded
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[3] > 0)
            .count()
            < 100
        {
            return Err(format!(
                "complex readout sample {sample} has no substantial ink"
            ));
        }
        // Red belongs only to the live formula: isolate it so the standalone
        // blue readout cannot hide a missing or static formula slot.
        let formula = decoded
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| {
                if pixel[3] > 0
                    && pixel[0].saturating_sub(pixel[1]) > 40
                    && pixel[0].saturating_sub(pixel[2]) > 40
                {
                    *pixel
                } else {
                    [0; 4]
                }
            })
            .collect::<Vec<_>>();
        if formula.iter().filter(|pixel| pixel[3] > 0).count() < 8 {
            return Err(format!(
                "complex formula sample {sample} has no visible red ink"
            ));
        }
        formula_frames.push(formula);
    }
    if expected[0] == expected[2] || expected[2] == expected[4] || expected[0] == expected[4] {
        return Err("complex readout did not visibly animate through zero to its endpoint".into());
    }
    if formula_frames[0] == formula_frames[2]
        || formula_frames[2] == formula_frames[4]
        || formula_frames[0] == formula_frames[4]
    {
        return Err(
            "complex formula slot did not visibly animate through zero to its endpoint".into(),
        );
    }
    Ok(Witness {
        first: expected[0].clone(),
        last: expected[4].clone(),
        frames,
    })
}

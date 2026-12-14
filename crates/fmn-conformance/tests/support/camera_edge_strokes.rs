//! Camera strokes are clipped as surfaces, including when their centerlines
//! lie just outside the viewport. A larger camera at the same pixel scale
//! provides an independent crop oracle through the production retained route.

use fmn_core::color::LinearRgba;
use fmn_mobject::{Mobject, RecordBuffer, RecordSchema, Stage};
use fmn_render::{
    Camera, CameraConfig, EngineIdentity, FrameConfig, RetainedFrameRenderer,
    RetainedFrameRendererConfig, ScreenMap, Tiling, Viewport,
};

const WIDTH: u32 = 64;
const HEIGHT: u32 = 48;

fn camera(enlarged: bool) -> Result<Camera, String> {
    let factor = if enlarged { 2 } else { 1 };
    let mut camera = Camera::new(CameraConfig {
        resolution: (WIDTH * factor, HEIGHT * factor),
        samples: 2,
        background: LinearRgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        },
        ..CameraConfig::default()
    })
    .map_err(|error| error.to_string())?;
    if enlarged {
        // Preserve both pixels per world unit and eye position. Scaling only
        // the frame would move the eye and cease to be a perspective oracle.
        let focal = camera.frame().focal_distance();
        let shape = camera.frame().shape().map(|value| value * 2.0);
        camera
            .frame_mut()
            .set_shape(shape)
            .map_err(|error| error.to_string())?;
        camera
            .frame_mut()
            .set_focal_distance(focal)
            .map_err(|error| error.to_string())?;
    }
    Ok(camera)
}

fn stage(edge: usize, width: f32, depth: f64, rejection: Option<usize>) -> Result<Stage, String> {
    let camera = camera(false)?;
    let half_width = 4.0 * camera.aspect_ratio();
    let radius = 0.005 * f64::from(width);
    let offset = if rejection == Some(0) {
        radius + 3.0
    } else {
        radius * 0.1
    };
    let focal = camera.frame().focal_distance();
    let points: [[f64; 3]; 2] = std::array::from_fn(|index| {
        let along = if index == 0 { -2.0 } else { 2.0 };
        let z = if rejection == Some(2) {
            focal + 2.0
        } else if index == 0 {
            -depth
        } else {
            depth
        };
        let w = 1.0 - z / focal;
        let (x, y) = match edge {
            0 => (-half_width - offset, along),
            1 => (half_width + offset, along),
            2 => (along, 4.0 + offset),
            _ => (along, -4.0 - offset),
        };
        // With varying depth this remains an oblique 3D line whose projected
        // centerline is outside the chosen side at every parameter value.
        [x * w, y * w, z]
    });
    let controls = [
        points[0],
        std::array::from_fn(|axis| 0.5 * (points[0][axis] + points[1][axis])),
        points[1],
    ];
    let mut records =
        RecordBuffer::new(RecordSchema::vmobject(), 3).map_err(|error| error.to_string())?;
    for (index, point) in controls.into_iter().enumerate() {
        records.write(index, "point", &point.map(|value| value as f32));
        records.write(index, "fill_rgba", &[0.0; 4]);
        records.write(index, "stroke_rgba", &[1.0; 4]);
        records.write(index, "stroke_width", &[width]);
    }
    let mut stage = Stage::new();
    let object = stage.add(Mobject::from_buffer(records));
    let uniforms = stage
        .uniforms_mut(object)
        .map_err(|error| error.to_string())?;
    uniforms.flat_stroke = true;
    uniforms.scale_stroke_with_zoom = true;
    uniforms.shading = [0.0; 3];
    if rejection == Some(1) {
        uniforms.clip_planes[0] = [0.0, 1.0, 0.0, -100.0];
    }
    stage
        .add_to_scene(object)
        .map_err(|error| error.to_string())?;
    Ok(stage)
}

fn render(stage: &Stage, camera: &Camera, threads: usize) -> Result<Vec<u8>, String> {
    let (width, height) = camera.pixel_shape();
    let mut renderer = RetainedFrameRenderer::new(RetainedFrameRendererConfig {
        frame: FrameConfig::new(
            Viewport { width, height },
            ScreenMap {
                scale: f64::from(height) / camera.frame().height(),
                origin: [0.5 * f64::from(width), 0.5 * f64::from(height)],
                y_up: false,
            },
            camera.background(),
        ),
        tiling: Tiling::default(),
        engine: EngineIdentity::certified(),
        threads,
    })
    .map_err(|error| error.to_string())?;
    renderer
        .render_with_camera(stage, camera)
        .map_err(|error| error.to_string())?;
    Ok(renderer.frame().as_bytes().to_vec())
}

fn ink(pixels: &[u8]) -> u64 {
    pixels
        .chunks_exact(8)
        .filter(|pixel| pixel[..6] != [0; 6])
        .count() as u64
}

/// Return `(fixture_cases, rendered_frames, visible_pixels)` after every
/// crop, nonblank, clipping-control and worker-count comparison succeeds.
pub fn run() -> Result<(u64, u64, u64), String> {
    let ordinary = camera(false)?;
    let enlarged = camera(true)?;
    let mut cases = 0;
    let mut frames = 0;
    let mut visible_pixels = 0;
    for depth in [0.0, 1.25] {
        for width in [40.0_f32, 120.0, 240.0] {
            for edge in 0..4 {
                let stage = stage(edge, width, depth, None)?;
                let mut baseline = None;
                for threads in [1, 4] {
                    let pixels = render(&stage, &ordinary, threads)?;
                    let large = render(&stage, &enlarged, threads)?;
                    frames += 2;
                    let visible = ink(&pixels);
                    if visible == 0 {
                        return Err(format!(
                            "edge {edge}, width {width}, depth {depth}: visible stroke disappeared"
                        ));
                    }
                    visible_pixels += visible;
                    for y in 0..HEIGHT as usize {
                        let actual = &pixels[y * WIDTH as usize * 8..(y + 1) * WIDTH as usize * 8];
                        let start = ((y + HEIGHT as usize / 2) * (2 * WIDTH as usize)
                            + WIDTH as usize / 2)
                            * 8;
                        let expected = &large[start..start + WIDTH as usize * 8];
                        if actual != expected {
                            return Err(format!(
                                "edge {edge}, width {width}, depth {depth}, threads {threads}: cropped stroke differs on row {y}"
                            ));
                        }
                    }
                    if baseline
                        .as_ref()
                        .is_some_and(|baseline| baseline != &pixels)
                    {
                        return Err("camera edge stroke depends on worker count".into());
                    }
                    baseline = Some(pixels);
                }
                cases += 1;
            }
        }
    }
    for rejection in 0..3 {
        let stage = stage(0, 120.0, 0.0, Some(rejection))?;
        for threads in [1, 4] {
            if ink(&render(&stage, &ordinary, threads)?) != 0 {
                return Err(format!(
                    "camera edge stroke violated clipping control {rejection}"
                ));
            }
            frames += 1;
        }
        cases += 1;
    }
    Ok((cases, frames, visible_pixels))
}

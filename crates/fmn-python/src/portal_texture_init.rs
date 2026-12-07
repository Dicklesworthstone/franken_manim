//! Constructor-time texture admission over the authored record schema.
//!
//! Atlas's existing builders prepare the immutable material and topology. This
//! boundary attaches those metadata to the actual hook-authored table without
//! replacing its fields, placement, family, uniforms or exported storage.

use crate::{
    BridgeMobject, PyRuntimeError, PyTypeError, PyValueError, StaleHandleError, native_error,
    parse_schema, stage_error, with_stage,
};
use fmn_mobject::{Mobject, RenderPrimitive, Stage};
use pyo3::prelude::*;

#[pyfunction]
fn _initialize_textured_object(
    target: &Bound<'_, BridgeMobject>,
    source: &Bound<'_, BridgeMobject>,
) -> PyResult<()> {
    super::detached(target)?;
    if target.is(source) {
        return Err(PyValueError::new_err("texture candidate must be distinct"));
    }
    let schema = parse_schema(target)?;
    for (name, width) in [
        ("point", 3),
        ("d_normal_point", 3),
        ("im_coords", 2),
        ("opacity", 1),
    ] {
        if schema.field_width(name) != Some(width) {
            return Err(PyValueError::new_err(
                "texture initialization requires point/normal vec3, im_coords vec2, and opacity scalar fields",
            ));
        }
    }
    let (primitive, count, image, validity) = with_stage(source, |stage, mob| -> PyResult<_> {
        let entry = stage
            .get(mob)
            .ok_or_else(|| StaleHandleError::new_err("texture candidate is stale"))?;
        let primitive = entry.render_primitive();
        let count = entry.buffer.len();
        let valid = if let Some((nu, nv)) = primitive.surface_resolution() {
            nu >= 2
                && nv >= 2
                && nu.checked_mul(nv) == Some(count)
                && count <= fmn_library::SURFACE_SAMPLING_BUDGET.max_samples()
        } else {
            primitive.is_triangle_mesh()
                && count > 0
                && count.is_multiple_of(3)
                && count <= fmn_library::SamplingBudget::DEFAULT.max_samples() * 3
        };
        if !valid {
            return Err(PyValueError::new_err(
                "texture candidate topology is inconsistent or exceeds the native sample budget",
            ));
        }
        let image = entry
            .image_resource()
            .cloned()
            .ok_or_else(|| PyTypeError::new_err("texture candidate has no image resource"))?;
        let validity = fmn_mobject::stage::surface_validity(&entry.buffer).map_err(native_error)?;
        Ok((primitive, count, image, validity))
    })??;
    // Schema descriptors can execute Python. No target write is allowed until
    // ownership has been checked again after all authored conversion points.
    if target.try_borrow()?.engine.is_some() {
        return Err(PyRuntimeError::new_err(
            "texture ownership changed during initialization",
        ));
    }
    with_stage(target, |stage, mob| -> PyResult<()> {
        let original = stage
            .get(mob)
            .ok_or_else(|| StaleHandleError::new_err("texture initialization target is stale"))?;
        if !fmn_mobject::stage::compatible_surface_schemas(original.buffer.schema(), &schema) {
            return Err(PyValueError::new_err(
                "texture schema changed during initialization",
            ));
        }
        if original.buffer.len() != count {
            return Err(PyValueError::new_err(
                "authored textured records must match native topology",
            ));
        }
        let current = original.render_primitive();
        let compatible = if let Some(resolution) = primitive.surface_resolution() {
            current.surface_resolution() == Some(resolution)
        } else {
            current.is_triangle_mesh()
        };
        let primitive = if current == RenderPrimitive::Vector {
            primitive
        } else if compatible {
            // A hook may select a camera-sorted policy after its stock point
            // initialization. Admission must retain that current policy.
            current
        } else {
            return Err(PyTypeError::new_err(
                "texture initialization cannot replace another render topology",
            ));
        };
        for name in ["point", "d_normal_point", "im_coords", "opacity"] {
            if original
                .buffer
                .read_column(name)
                .is_none_or(|values| values.iter().any(|value| !value.is_finite()))
            {
                return Err(PyValueError::new_err(
                    "textured positions, normals, UVs and opacity must be finite",
                ));
            }
        }
        let own_validity =
            fmn_mobject::stage::surface_validity(&original.buffer).map_err(native_error)?;
        // Only the first admission can add the optional lane. Subsequent calls
        // preserve any authored mask edits. Promotion retains all custom fields;
        // old-schema views follow the normal detached-generation contract.
        let promoted = if own_validity.is_none() {
            validity
                .as_ref()
                .map(|mask| {
                    fmn_mobject::stage::with_surface_validity(&original.buffer, mask)
                        .map_err(native_error)
                })
                .transpose()?
        } else {
            None
        };
        let children = original.submobjects().to_vec();
        // Placement validation is private. Publishing baked coordinates here
        // would replace authored object-space data or detach existing views.
        let mut preparation = Stage::new();
        let copy = stage
            .copy_entry_into(mob, &mut preparation)
            .map_err(stage_error)?;
        preparation.bake_placement(copy).map_err(stage_error)?;
        let prepared = preparation
            .get(copy)
            .ok_or_else(|| StaleHandleError::new_err("texture preparation is stale"))?;
        for name in ["point", "d_normal_point"] {
            if prepared
                .buffer
                .read_column(name)
                .is_none_or(|values| values.iter().any(|value| !value.is_finite()))
            {
                return Err(PyValueError::new_err(
                    "texture placement must produce finite positions and normal controls",
                ));
            }
        }
        let original = stage.get(mob).expect("prechecked texture target");
        let placement = original.placement();
        let scratch = promoted
            .as_ref()
            .unwrap_or(&original.buffer)
            .snapshot_clone();
        let value = Mobject::from_buffer(scratch.snapshot_clone())
            .with_uniforms(*original.uniforms())
            .with_z_index(stage.z_index(mob))
            .with_image_resource(image)
            .with_render_primitive(primitive);
        let candidate = stage.add(value);
        let prepare = (|| {
            stage.set_placement(candidate, placement)?;
            // Share the exact child handles while transferring root metadata.
            // become skips identical members, so their data, views, parents
            // and runtime state remain their own. Deleting this temporary root
            // removes only its temporary edges, never the authored children.
            for child in children {
                stage.attach(candidate, child)?;
            }
            Ok::<(), fmn_mobject::StageError>(())
        })();
        if let Err(error) = prepare {
            let _ = stage.delete(candidate);
            return Err(stage_error(error));
        }
        // Generic become transfers records too. Isolate that write on private
        // scratch and restore the exact live RecordBuffer afterward. No host
        // callback can observe these temporary edges or records.
        let retained = std::mem::replace(
            &mut stage
                .get_mut(mob)
                .expect("prechecked texture target")
                .buffer,
            scratch,
        );
        let result = stage
            .become_mobject(mob, candidate, false)
            .map_err(stage_error);
        stage
            .get_mut(mob)
            .expect("prechecked texture target")
            .buffer = if result.is_ok() {
            promoted.unwrap_or(retained)
        } else {
            retained
        };
        let cleanup = stage.delete(candidate).map_err(stage_error);
        result?;
        cleanup?;
        Ok(())
    })?
}

pub(super) fn install(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(_initialize_textured_object, module)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use pyo3::prelude::*;

    #[test]
    fn authored_textured_object_lifecycle_and_native_rendering() {
        crate::with_python_test_module("textured subclass lifecycle", |py, _module, globals| {
            let source =
                std::ffi::CString::new(include_str!("../tests/textured_lifecycle.py")).unwrap();
            py.run(source.as_c_str(), Some(globals), Some(globals))
                .inspect_err(|error| error.print(py))
                .expect("native texture lifecycle definitions");
            globals
                .get_item("run_textured_lifecycle")
                .unwrap()
                .unwrap()
                .call0()
                .inspect_err(|error| error.print(py))
                .expect("native textured subclass lifecycle");
        });
    }
}

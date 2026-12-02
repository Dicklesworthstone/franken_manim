//! Bounded Python admission for the native SVG inherited-style contract.
//! Kept separate from proxy publication so admission has no receiver effects.

use fmn_library::svg::{
    MAX_SVG_STYLE_DEFAULT_BYTES, MAX_SVG_STYLE_DEFAULT_PROPERTIES, SvgStyleDefaults,
};
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyString};

/// Freeze the authored config-style hook's strings before releasing Python.
/// Neither key nor value extraction calls authored conversion code, and the
/// independent defaults budget is checked before copying each string.
pub(super) fn from_py(value: &Bound<'_, PyAny>) -> PyResult<SvgStyleDefaults> {
    let properties = value.cast::<PyDict>().map_err(|_| {
        PyTypeError::new_err("SVG style_defaults must be a dict of SVG property strings")
    })?;
    if properties.len() > MAX_SVG_STYLE_DEFAULT_PROPERTIES {
        return Err(PyValueError::new_err(format!(
            "SVG style defaults exceed {MAX_SVG_STYLE_DEFAULT_PROPERTIES} properties"
        )));
    }
    let mut entries = Vec::with_capacity(properties.len());
    let mut bytes = 0usize;
    for (key, value) in properties.iter() {
        let key = key.cast::<PyString>()?.to_str()?;
        let value = value.cast::<PyString>()?.to_str()?;
        bytes = bytes.saturating_add(key.len()).saturating_add(value.len());
        if bytes > MAX_SVG_STYLE_DEFAULT_BYTES {
            return Err(PyValueError::new_err(format!(
                "SVG style defaults exceed {MAX_SVG_STYLE_DEFAULT_BYTES} bytes"
            )));
        }
        entries.push((key.to_owned(), value.to_owned()));
    }
    SvgStyleDefaults::from_properties(
        entries
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str())),
    )
    .map_err(|error| PyValueError::new_err(error.to_string()))
}

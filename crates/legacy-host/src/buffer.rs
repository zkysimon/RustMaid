use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyBytes;

/// The generated Pyrogram codecs read from a seekable stream. BytesIO silently
/// returns short reads, which integer codecs can otherwise interpret as zero.
#[pyclass]
pub struct TlBuffer {
    bytes: Py<PyBytes>,
    offset: usize,
}

impl TlBuffer {
    pub fn new(bytes: Bound<'_, PyBytes>) -> Self {
        Self {
            bytes: bytes.unbind(),
            offset: 0,
        }
    }
}

#[pymethods]
impl TlBuffer {
    #[pyo3(signature=(size=-1))]
    fn read<'py>(&mut self, py: Python<'py>, size: isize) -> PyResult<Bound<'py, PyBytes>> {
        let bytes = self.bytes.bind(py).as_bytes();
        let remaining = &bytes[self.offset..];
        let count = if size < 0 {
            remaining.len()
        } else {
            size as usize
        };
        let data = remaining
            .get(..count)
            .ok_or_else(|| PyValueError::new_err("truncated TL payload"))?;
        self.offset += count;
        Ok(PyBytes::new(py, data))
    }

    #[pyo3(signature=(offset, whence=0))]
    fn seek(&mut self, py: Python<'_>, offset: isize, whence: i32) -> PyResult<usize> {
        let length = self.bytes.bind(py).as_bytes().len();
        let base = match whence {
            0 => 0,
            1 => self.offset,
            2 => length,
            _ => return Err(PyValueError::new_err("unknown TL stream seek origin")),
        };
        self.offset = base
            .checked_add_signed(offset)
            .filter(|n| *n <= length)
            .ok_or_else(|| PyValueError::new_err("invalid TL stream offset"))?;
        Ok(self.offset)
    }

    fn tell(&self) -> usize {
        self.offset
    }
}

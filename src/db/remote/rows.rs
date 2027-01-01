//! Batch the grid's existing UTF-8 text and offsets directly. Row count,
//! column count and offsets are little-endian u32. The last offset gives
//! the text length. Only document results need the optional tag trailer.
use super::*;

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Tags(#[serde(deserialize_with = "decode_cell_types")] pub Vec<Vec<&'static str>>);

#[cfg(any(test, driver_worker))]
#[derive(Default)]
pub(super) struct Batch {
    data: Vec<u8>,
    count: u32,
    pub tags: Tags,
}

#[cfg(any(test, driver_worker))]
impl Batch {
    pub fn push(&mut self, text: &str, ends: &[u32]) {
        if self.count == 0 {
            self.data.extend_from_slice(&[0; 4]);
        }
        self.data
            .extend_from_slice(&(ends.len() as u32).to_le_bytes());
        for offset in ends {
            self.data.extend_from_slice(&offset.to_le_bytes());
        }
        self.data.extend_from_slice(text.as_bytes());
        self.count += 1;
    }

    pub fn full(&self) -> bool {
        self.count >= 512 || self.data.len() >= 256 * 1024
    }

    pub fn flush(&mut self, send: impl FnOnce(&[u8])) {
        if self.count == 0 {
            return;
        }
        self.data[..4].copy_from_slice(&self.count.to_le_bytes());
        if !self.tags.0.is_empty() {
            rmp_serde::encode::write(&mut self.data, &self.tags).unwrap();
            self.tags.0.clear();
        }
        send(&self.data);
        self.count = 0;
        self.data.clear();
    }
}

fn word(data: &mut &[u8]) -> Result<u32, DbError> {
    let (bytes, rest) = data.split_first_chunk::<4>().ok_or_else(protocol)?;
    *data = rest;
    Ok(u32::from_le_bytes(*bytes))
}

pub(super) fn unpack(mut data: &[u8], rows: &mut Vec<Row>) -> Result<Tags, DbError> {
    let count = word(&mut data)? as usize;
    if !(1..=512).contains(&count) {
        return Err(protocol());
    }
    rows.reserve(count);
    for _ in 0..count {
        let cols = word(&mut data)? as usize;
        if cols > data.len() / 4 {
            return Err(protocol());
        }
        let mut ends = Vec::with_capacity(cols);
        let mut start = 0;
        for _ in 0..cols {
            let offset = word(&mut data)?;
            let end = offset & !NULL;
            if end < start || offset & NULL != 0 && end != start {
                return Err(protocol());
            }
            ends.push(offset);
            start = end;
        }
        let bytes = data.split_off(..start as usize).ok_or_else(protocol)?;
        let text = std::str::from_utf8(bytes).map_err(|_| protocol())?;
        if ends
            .iter()
            .any(|offset| !text.is_char_boundary((offset & !NULL) as usize))
        {
            return Err(protocol());
        }
        rows.push(Row {
            text: text.into(),
            ends: ends.into_boxed_slice(),
        });
    }
    if data.is_empty() {
        return Ok(Tags::default());
    }
    let tags: Tags = decode(data)?;
    if tags.0.len() != count {
        return Err(protocol());
    }
    Ok(tags)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_can_reuse_the_builder_before_the_batch_is_sent() {
        let mut batch = Batch::default();
        let mut builder = RowBuilder::default();
        for value in [Some("λ"), None, Some(""), Some("🚲")] {
            builder.push(value);
            builder.push(Some("x"));
            builder
                .finish_with(|text, ends| batch.push(text, ends))
                .unwrap();
        }
        let mut rows = Vec::new();
        batch.flush(|data| {
            unpack(data, &mut rows).unwrap();
        });
        let expected = [Some("λ"), None, Some(""), Some("🚲")]
            .map(|value| Row::new([value, Some("x")]).unwrap());
        assert_eq!(rows, expected);
    }

    #[test]
    fn batches_preserve_nulls_empty_cells_document_types_and_utf8() {
        let row = Row::new([Some("λ"), None, Some(""), Some("🚲")]).unwrap();
        let mut batch = Batch::default();
        for i in 0..512 {
            batch.push(&row.text, &row.ends);
            batch
                .tags
                .0
                .push(vec!["string", "null", "string", "string"]);
            assert_eq!(batch.full(), i == 511);
        }
        batch.flush(|data| {
            let mut rows = Vec::new();
            let tags = unpack(data, &mut rows).unwrap();
            assert_eq!(tags.0.len(), 512);
            assert_eq!(tags.0[511][1], "null");
            assert_eq!(rows, vec![row.clone(); 512]);
        });
        batch.push(&row.text, &row.ends);
        batch.flush(|data| {
            for end in 0..data.len() {
                assert!(unpack(&data[..end], &mut Vec::new()).is_err());
            }
            for end in [1u32, 3, NULL | 2, u32::MAX] {
                let mut invalid = data.to_vec();
                invalid[8..12].copy_from_slice(&end.to_le_bytes());
                assert!(unpack(&invalid, &mut Vec::new()).is_err());
            }
        });
    }
}

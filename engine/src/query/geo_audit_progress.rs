use super::*;
// Proven segments populate the existing bounded cache from fast values, never the store.
enum PointSource {
    Written(tantivy::columnar::Column<u64>),
    Legacy(tantivy::store::StoreReader),
}
impl PointSource {
    fn new(reader: &SegmentReader) -> Option<Self> {
        Some(match crate::index::geo_coordinates::open(reader).ok()? {
            Some(column) => Self::Written(column),
            None => Self::Legacy(reader.get_store_reader_bounded(1, INDEX_BYTES).ok()?),
        })
    }
    fn written(&self) -> bool {
        matches!(self, Self::Written(_))
    }
    fn locations(&self, id: u32, converter: &DocumentConverter) -> Option<Vec<(f64, f64)>> {
        match self {
            Self::Written(column) => {
                let rows = column.index.value_row_ids(id);
                // Bound both the temporary bit key and decoded coordinate buffer.
                if rows.end - rows.start > 3 * (DOCUMENT_BYTES / 32) as u32 {
                    return None;
                }
                crate::index::geo_coordinates::Locations::read(column, id)
                    .ok()?
                    .points()
                    .ok()
            }
            Self::Legacy(store) => {
                let stored: TantivyDocument =
                    store.get_bounded(id, BLOCK_BYTES, DOCUMENT_BYTES).ok()?;
                converter.geolocs_from_tantivy(&stored).ok()
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Progress {
    pub coverage: Coverage,
    dictionary: HashMap<Vec<(u64, u64)>, u32>,
    point_bytes: usize,
    members: Vec<u32>,
    group: usize,
    cell: usize,
    member: usize,
    flat: bool,
    flat_point: usize,
    flat_level: u32,
}
impl Progress {
    #[cfg(test)]
    pub fn dictionary_bytes_for_test(&self) -> usize {
        self.dictionary.capacity() * 40 + self.point_bytes
    }
    pub fn new(reader: &SegmentReader) -> Option<Self> {
        let count = reader.max_doc() as usize;
        (count.checked_mul(4)? <= SEGMENT_BYTES).then(|| Self {
            coverage: Coverage {
                docs: Vec::with_capacity(count),
                ..Default::default()
            },
            ..Default::default()
        })
    }
    pub(super) fn flat(reader: &SegmentReader) -> Option<Self> {
        let count = reader.max_doc() as usize;
        let capacity = SEGMENT_BYTES.checked_sub((count + 1).checked_mul(4)?)? / 16;
        (capacity > 0).then(|| Self {
            flat: true,
            coverage: Coverage {
                offsets: Vec::with_capacity(count + 1),
                points: Vec::with_capacity(capacity),
                ..Default::default()
            },
            ..Default::default()
        })
    }
    pub fn advance(
        &mut self,
        reader: &SegmentReader,
        converter: &DocumentConverter,
        mut available: impl FnMut() -> bool,
    ) -> Option<bool> {
        if !available() {
            return Some(false);
        }
        if self.flat {
            return self.advance_flat(reader, converter, available);
        }
        match self.advance_shared(reader, converter, &mut available) {
            Some(result) => Some(result),
            None => {
                *self = Self::flat(reader)?;
                self.advance_flat(reader, converter, available)
            }
        }
    }
    fn advance_shared(
        &mut self,
        reader: &SegmentReader,
        converter: &DocumentConverter,
        available: &mut impl FnMut() -> bool,
    ) -> Option<bool> {
        let field = reader.schema().get_field("_geo_cells").ok()?;
        let inverted = reader.inverted_index(field).ok()?;
        let source = PointSource::new(reader)?;
        let count = reader.max_doc() as usize;
        for id in self.coverage.docs.len() as u32..reader.max_doc() {
            if !available() {
                return Some(false);
            }
            let points = source.locations(id, converter)?;
            let key: Vec<_> = points
                .iter()
                .map(|p| (p.0.to_bits(), p.1.to_bits()))
                .collect();
            let code = match self.dictionary.get(&key) {
                Some(code) => *code,
                None => {
                    let code = self.coverage.offsets.len() as u32;
                    self.point_bytes += points.len() * 16;
                    self.coverage
                        .offsets
                        .push(self.coverage.points.len() as u32);
                    self.coverage.points.extend(points);
                    self.dictionary.insert(key, code);
                    if self.coverage.bytes() > SEGMENT_BYTES
                        || self.dictionary.capacity() * 40 + self.point_bytes > SEGMENT_BYTES
                    {
                        return None;
                    }
                    code
                }
            };
            self.coverage.docs.push(code);
        }
        if source.written() {
            self.dictionary = HashMap::new();
            if self.group != count {
                self.coverage
                    .offsets
                    .push(self.coverage.points.len() as u32);
                self.group = count;
            }
            return (self.coverage.bytes() <= SEGMENT_BYTES).then_some(true);
        }
        if self.members.is_empty() {
            self.dictionary = HashMap::new();
            self.members = (0..reader.max_doc()).collect();
            self.members
                .sort_unstable_by_key(|id| (self.coverage.docs[*id as usize], *id));
            self.coverage
                .offsets
                .push(self.coverage.points.len() as u32);
            if self.coverage.bytes() > SEGMENT_BYTES {
                return None;
            }
        }
        while self.group < count {
            let code = self.coverage.docs[self.members[self.group] as usize];
            let end = self.group
                + self.members[self.group..]
                    .partition_point(|id| self.coverage.docs[*id as usize] == code);
            let cells = self
                .coverage
                .locations(self.members[self.group])
                .iter()
                .flat_map(|&(lat, lng)| (0..=16).step_by(2).map(move |level| cell(lat, lng, level)))
                .collect::<BTreeSet<_>>();
            if count * 4 + cells.len() * 32 > SEGMENT_BYTES {
                return None;
            }
            for (n, cell) in cells.into_iter().enumerate().skip(self.cell) {
                if !available() {
                    return Some(false);
                }
                let mut postings = inverted
                    .read_postings(&Term::from_field_u64(field, cell), IndexRecordOption::Basic)
                    .ok()??;
                while self.group + self.member < end {
                    if !available() {
                        self.cell = n;
                        return Some(false);
                    }
                    let id = self.members[self.group + self.member];
                    if postings.seek(id) != id {
                        return None;
                    }
                    self.member += 1;
                }
                self.member = 0;
                self.cell = n + 1;
            }
            self.group = end;
            self.cell = 0;
        }
        Some(true)
    }
    fn advance_flat(
        &mut self,
        reader: &SegmentReader,
        converter: &DocumentConverter,
        mut available: impl FnMut() -> bool,
    ) -> Option<bool> {
        let field = reader.schema().get_field("_geo_cells").ok()?;
        let inverted = reader.inverted_index(field).ok()?;
        let source = PointSource::new(reader)?;
        if self.coverage.offsets.len() > reader.max_doc() as usize {
            return Some(true);
        }
        for id in self.coverage.offsets.len() as u32..reader.max_doc() {
            if !available() {
                return Some(false);
            }
            let points = source.locations(id, converter)?;
            if self.coverage.points.len().checked_add(points.len())?
                > self.coverage.points.capacity()
            {
                return None;
            }
            while !source.written() && self.flat_point < points.len() {
                let (lat, lng) = points[self.flat_point];
                while self.flat_level <= 16 {
                    if !available() {
                        return Some(false);
                    }
                    let mut postings = inverted
                        .read_postings(
                            &Term::from_field_u64(field, cell(lat, lng, self.flat_level)),
                            IndexRecordOption::Basic,
                        )
                        .ok()??;
                    if postings.seek(id) != id {
                        return None;
                    }
                    self.flat_level += 2;
                }
                self.flat_level = 0;
                self.flat_point += 1;
            }
            self.flat_point = 0;
            self.coverage
                .offsets
                .push(self.coverage.points.len() as u32);
            self.coverage.points.extend(points);
        }
        self.coverage
            .offsets
            .push(self.coverage.points.len() as u32);
        self.coverage.points.shrink_to_fit();
        Some(true)
    }
}

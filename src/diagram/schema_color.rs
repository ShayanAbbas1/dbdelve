use std::collections::HashMap;

use crate::db::SchemaGraph;
use crate::theme::{ConnectionColor, color::Srgb};

use super::layout::{Group, Subject};

pub const FRAME_OPACITY: f32 = 0.55;
pub const HEADER_OPACITY: f32 = 0.72;
pub const HEADER_ACCENT_HEIGHT: f32 = 2.0;

/// The same swatches for the canvas and the file exports. Sorting by schema
/// keeps catalogue order from changing a colour. Names still identify tables
/// when a diagram has enough schemas to use a swatch twice.
#[derive(Debug)]
pub struct SchemaColors(HashMap<String, Srgb>);

impl SchemaColors {
    pub fn new(graph: &SchemaGraph) -> Self {
        if graph.schemas.len() <= 1 {
            return Self(HashMap::new());
        }
        let mut names: Vec<&str> = graph.schemas.iter().map(|name| &**name).collect();
        names.sort_unstable();
        names.dedup();
        let swatches = [
            ConnectionColor::Blue,
            ConnectionColor::Orange,
            ConnectionColor::Green,
            ConnectionColor::Purple,
            ConnectionColor::Yellow,
            ConnectionColor::Red,
        ]
        .map(ConnectionColor::swatch);
        Self(
            names
                .into_iter()
                .zip(swatches.into_iter().cycle())
                .map(|(name, swatch)| (name.to_owned(), swatch))
                .collect(),
        )
    }

    pub fn for_card(&self, graph: &SchemaGraph, subject: Subject) -> Option<Srgb> {
        match subject {
            Subject::Table(table) => self.0.get(&*graph.tables[table as usize].schema).copied(),
            Subject::Stub(_) => None,
        }
    }

    pub fn for_frame(&self, frame: &Group) -> Option<Srgb> {
        if frame.across_schemas {
            return None;
        }
        self.0.get(&frame.label).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagram::{layout::schema, tests::three_schemas};

    #[test]
    fn matching_frames_and_headers_keep_their_accent_in_any_catalogue_order() {
        let mut graph = three_schemas();
        // A real schema with this name gets a colour. The similarly named
        // mixed frame remains neutral.
        for table in &mut graph.tables {
            if table.schema == "a" {
                table.schema = "Across schemas".into();
            }
        }
        graph.schemas[0] = "Across schemas".into();
        let layout = schema(&graph, false);
        let colors = SchemaColors::new(&graph);
        let first = colors.for_card(&graph, Subject::Table(0)).unwrap();
        let second = colors.for_card(&graph, Subject::Table(4)).unwrap();

        assert_ne!(first, second);
        assert_eq!(colors.for_card(&graph, Subject::Table(8)), Some(first));
        assert_eq!(colors.for_frame(&layout.groups[0]), Some(first));
        assert_eq!(colors.for_frame(&layout.groups[3]), None);
        assert_eq!(colors.for_card(&graph, Subject::Stub(5)), None);

        graph.schemas.reverse();
        let reversed = SchemaColors::new(&graph);
        assert_eq!(reversed.for_card(&graph, Subject::Table(0)), Some(first));
        assert_eq!(reversed.for_card(&graph, Subject::Table(4)), Some(second));
    }
}

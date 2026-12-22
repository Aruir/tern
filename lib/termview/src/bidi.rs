//! Visual columns for primary-screen output. Resolve a whole grid row before
//! splitting it for paint; ANSI styles, links and selection do not break words.

use std::ops::Range;

use stencil_term::Run;
use unicode_bidi::{BidiClass, Level, ParagraphBidiInfo, bidi_class};
use unicode_bidi_mirroring::get_mirrored;

use crate::look::{cell_starts, char_cols};

/// The view of a row whose cell order or mirrored characters differ from the
/// PTY.
pub struct VisualRow {
	/// Paintable runs in left-to-right screen order.
	pub runs: Vec<Run>,
	logical:  Vec<u16>,
	visual:   Vec<(u16, bool)>,
}

impl VisualRow {
	/// Applies the Unicode bidi algorithm with a left-to-right grid base and
	/// one paragraph per physical row. Joining scripts still need directional
	/// shaping across cells, so they keep the addressed layout for now.
	pub fn new(runs: &[Run]) -> Option<Self> {
		let mut has_rtl = false;
		for c in runs
			.iter()
			.filter(|run| !run.text.is_ascii())
			.flat_map(|run| run.text.chars())
		{
			match bidi_class(c) {
				BidiClass::R => has_rtl = true,
				BidiClass::AL => return None,
				_ => {},
			}
		}
		if !has_rtl {
			return None;
		}

		let mut text = String::new();
		let mut starts = Vec::new();
		let mut cells = Vec::new();
		let mut end = 0;
		for (i, run) in runs.iter().enumerate() {
			// Holes and sized blocks have positions independent of the text.
			if run.col != end || run.multicell.is_some() {
				return None;
			}
			let width = char_cols(run)?;
			end += run.cols;
			cell_starts(run, &mut starts);
			let mut col = run.col;
			for &start in &starts {
				cells.push((i, text.len() + start, col, width));
				col += width;
			}
			text.push_str(&run.text);
		}

		let bidi = ParagraphBidiInfo::new(&text, Some(Level::ltr()));
		let levels = bidi.reordered_levels(0..text.len());
		let levels: Vec<_> = cells.iter().map(|&(_, byte, ..)| levels[byte]).collect();
		let mut row = Self {
			runs:    Vec::new(),
			logical: Vec::with_capacity(usize::from(end)),
			visual:  vec![(0, false); usize::from(end)],
		};
		let mut previous = None;
		let mut at = 0;
		for i in ParagraphBidiInfo::reorder_visual(&levels) {
			let (source, start, col, width) = cells[i];
			let stop = cells.get(i + 1).map_or(text.len(), |cell| cell.1);
			let rtl = levels[i].is_rtl();
			for dx in 0..width {
				row.logical.push(col + dx);
				row.visual[usize::from(col + dx)] = (at + dx, rtl);
			}
			let original = &runs[source];
			let run = if previous == Some(source)
				&& let Some(run) = row.runs.last_mut()
			{
				run
			} else {
				previous = Some(source);
				row.runs.push_mut(Run {
					text:      String::new(),
					clusters:  Vec::new(),
					col:       at,
					cols:      0,
					pen:       original.pen,
					link:      original.link,
					mark:      original.mark,
					selected:  original.selected,
					multicell: None,
				})
			};
			if !original.clusters.is_empty() {
				#[expect(
					clippy::cast_possible_truncation,
					reason = "run byte offset fits the terminal's cluster index"
				)]
				run.clusters.push(run.text.len() as u32);
			}
			let cell = &text[start..stop];
			let mut chars = cell.chars();
			if rtl && let Some(mirror) = chars.next().and_then(get_mirrored) {
				run.text.push(mirror);
				run.text.push_str(chars.as_str());
			} else {
				run.text.push_str(cell);
			}
			run.cols += width;
			at += width;
		}
		Some(row)
	}

	/// The PTY column under a painted column, including blanks beyond the runs.
	pub fn logical_col(&self, col: u16) -> u16 {
		self.logical.get(usize::from(col)).copied().unwrap_or(col)
	}

	/// A PTY column's painted column and whether it reads right to left.
	pub fn visual_col(&self, col: u16) -> (u16, bool) {
		self
			.visual
			.get(usize::from(col))
			.copied()
			.unwrap_or((col, false))
	}
}

/// Disjoint visual spans for a logical selection, match or link.
pub fn spans(row: Option<&VisualRow>, mut cols: Range<u16>) -> impl Iterator<Item = Range<u16>> {
	let mut visual = 0..row
		.map_or(0, |row| u16::try_from(row.logical.len()).unwrap_or(u16::MAX))
		.max(cols.end);
	std::iter::from_fn(move || {
		let Some(row) = row else {
			return (!cols.is_empty()).then(|| std::mem::take(&mut cols));
		};
		let start = visual.find(|&v| cols.contains(&row.logical_col(v)))?;
		let end = visual
			.find(|&v| !cols.contains(&row.logical_col(v)))
			.unwrap_or(visual.end);
		Some(start..end)
	})
}

#[cfg(test)]
mod tests {
	use stencil_term::Screen;

	use super::*;

	#[test]
	fn hebrew_reorders_across_styles_without_splitting_cells() {
		let mut screen = Screen::new(32, 1);
		screen.feed("A שָ\x1b[31mלו\x1b[0mם 123 界".as_bytes());
		screen.select((0, 2), (0, 3));
		let row = VisualRow::new(&screen.runs(0)).unwrap();
		let text: String = row.runs.iter().map(|run| run.text.as_str()).collect();
		assert_eq!(text, "A 123 םולשָ 界");
		assert_eq!(
			row.runs
				.iter()
				.filter(|run| run.selected)
				.map(|run| run.text.as_str())
				.collect::<String>(),
			"לשָ"
		);
		assert_eq!((row.logical_col(8), row.visual_col(2)), (3, (9, true)));
		assert_eq!((row.logical_col(11), row.logical_col(12)), (11, 12));
		assert_eq!(screen.selection_text().as_deref(), Some("שָל"));
		assert_eq!(spans(Some(&row), 2..8).collect::<Vec<_>>(), [2..3, 5..10]);
	}

	#[test]
	fn brackets_inside_hebrew_are_mirrored() {
		let mut screen = Screen::new(16, 1);
		screen.feed("א(ב)ג".as_bytes());
		let row = VisualRow::new(&screen.runs(0)).unwrap();
		assert_eq!(row.runs[0].text, "ג(ב)א");
	}
}

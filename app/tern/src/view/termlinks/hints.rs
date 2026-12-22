//! Keyboard selection of the visible terminal's link targets. A label never
//! changes destinations: scrolling, pane changes and new terminal output end
//! the pick rather than relabeling the cells under the user's fingers.

use std::path::{Path, PathBuf};

use stencil_platform::Event;
use stencil_term::Screen;
use stencil_termview::Grid;
use stencil_ui::{Document, EventKind, Key, NodeId, Tag, css::Property as P, gfx::Rect};

use super::{
	ARM_MS, Link, Mark, Tern, ask_paths, body_of, grid_shows, host_home, hosts, open_link, scan,
};
use crate::session::{Pane, Session};

const LETTERS: &[u8; 26] = b"asdfghjklqwertyuiopzxcvbnm";
const CAPACITY: usize = LETTERS.len() * LETTERS.len();

/// The action taken when a badge is typed.
#[derive(Clone, Copy)]
pub(in crate::view) enum Mode {
	/// Follow the normal terminal link route and confirmation policy.
	Open,
	/// Copy the URL or resolved path without following it.
	Copy,
}

/// Keys consumed on press must not send repeats or releases to the shell,
/// even when that press picked a link and closed the overlay.
#[derive(Default)]
struct Held(Vec<Key>);

struct Picker {
	pane:     u64,
	layer:    NodeId,
	viewport: (u64, usize, u16, u16),
	cwd:      Option<PathBuf>,
	mode:     Mode,
	until:    f64,
	marks:    Vec<Mark>,
	choices:  Option<Vec<usize>>,
	prefix:   Option<u8>,
}

fn terminal<'a>(
	session: &'a Session,
	stage: &super::super::stage::Stage,
	ui: &Document,
) -> Option<(&'a Pane, &'a Screen, NodeId)> {
	let pane = session.focused()?;
	let body = body_of(ui, stage.pane_root(pane.id)?)?;
	stage.grid_handle(pane.id)?;
	let screen = pane.term.as_ref().or(pane.ended.as_ref())?.screen();
	grid_shows(screen).then_some((pane, screen, body))
}

/// Whether the focused pane has a terminal viewport to mark.
pub(in crate::view) fn available(app: &Tern) -> bool {
	terminal(&app.session, &app.stage, &app.ui).is_some()
}

const fn viewport(screen: &Screen) -> (u64, usize, u16, u16) {
	(screen.version(), screen.display_offset(), screen.rows(), screen.cols())
}

fn cwd(pane: &Pane) -> Option<&Path> {
	pane.dir.host.is_none().then_some(pane.dir.path.as_path())
}

/// Take a snapshot of the terminal viewport; ask for candidate paths off the UI
/// thread.
pub(in crate::view) fn start(app: &mut Tern, mode: Mode) {
	cancel(app);
	let Some((pane, screen, body)) = terminal(&app.session, &app.stage, &app.ui) else {
		tracing::trace!("link hints require a visible terminal");
		return;
	};
	let id = pane.id;
	let view = viewport(screen);
	let dir = cwd(pane);
	let host = hosts::host_of(id);
	let links = &mut app.links;
	let home = host_home(host, &mut links.home);
	let mut marks = Vec::new();
	let mut bare = Vec::new();
	scan(
		&mut marks,
		&mut links.line,
		&mut links.written,
		screen,
		dir.map(|cwd| (host, cwd, home)),
		Some(&mut bare),
	);
	marks.append(&mut bare);
	tracing::trace!(pane = id, candidates = marks.len(), "scanned terminal link hints");
	if marks.is_empty() {
		empty(&mut app.ui);
		return;
	}
	let ui = &mut app.ui;
	let layer = stencil_ui::ui!(retain ui, body => <div class="tn-link-hints" aria-hidden="true"/>);
	let until = ui.now + ARM_MS;
	ui.set_state(ui.root(), Picker {
		pane: id,
		layer,
		viewport: view,
		cwd: dir.map(ToOwned::to_owned),
		mode,
		until,
		marks,
		choices: None,
		prefix: None,
	});
	ui.after_for(layer, ARM_MS, |doc| doc.wake_at(doc.now));
}

pub(super) fn pending(ui: &Document) -> bool {
	ui.state::<Picker>(ui.root())
		.is_some_and(|p| p.choices.is_none())
}

fn empty(ui: &mut Document) {
	stencil_kit::toast(ui, &stencil_i18n::tr!("core.terminal.no_visible_links"), "");
}

fn cancel(app: &mut Tern) {
	if let Some(p) = app.ui.take_state::<Picker>(app.ui.root()) {
		app.ui.remove(p.layer);
	}
}

fn placement<'a>(app: &'a Tern, p: &Picker) -> Option<(&'a Grid, Rect)> {
	let modal = app.ui.layer_owns_keys();
	let mounted = app.ui.contains(p.layer);
	if modal || !mounted {
		tracing::trace!(modal, mounted, "terminal link hints lost their input scope");
		return None;
	}
	let (pane, screen, body) = terminal(&app.session, &app.stage, &app.ui)?;
	let view = viewport(screen);
	if pane.id != p.pane || p.viewport != view || p.cwd.as_deref() != cwd(pane) {
		tracing::trace!(pane = pane.id, before = ?p.viewport, after = ?view, "terminal link hint viewport changed");
		return None;
	}
	Some((app.stage.grid(&app.ui, p.pane)?, app.ui.rect_now(body).raw()))
}

/// Resolve paths once, then keep the labels fixed while the overlay is up.
pub(super) fn fit(app: &mut Tern) {
	let root = app.ui.root();
	let Some(mut p) = app.ui.take_state::<Picker>(root) else {
		return;
	};
	if placement(app, &p).is_none() {
		app.ui.remove(p.layer);
		return;
	}
	if p.choices.is_none() {
		ask_paths(&p.marks, &mut app.links.exists, &app.session, &mut app.files);
		let exists = &app.links.exists;
		if app.ui.now < p.until
			&& p
				.marks
				.iter()
				.any(|m| m.eligible(&p.marks, exists) && m.ready(exists).is_none())
		{
			app.ui.set_state(root, p);
			return;
		}
		let (grid, bounds) = placement(app, &p).unwrap();
		let mut choices: Vec<_> = p
			.marks
			.iter()
			.enumerate()
			.filter_map(|(i, m)| {
				(m.eligible(&p.marks, exists) && m.ready(exists) == Some(true))
					.then(|| anchor(&app.ui, grid, p.viewport.1, bounds, m))
					.flatten()
					.map(|r| (i, r))
			})
			.collect();
		choices.sort_by(|(_, a), (_, b)| a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x)));
		tracing::trace!(visible = choices.len(), "placed terminal link hints");
		p.choices = Some(choices.into_iter().take(CAPACITY).map(|(i, _)| i).collect());
	}
	let choices = p.choices.as_deref().unwrap();
	if choices.is_empty() {
		app.ui.remove(p.layer);
		empty(&mut app.ui);
		return;
	}
	let (grid, bounds) = placement(app, &p).unwrap();
	let mut labels = choices
		.iter()
		.enumerate()
		.filter_map(|(i, &mark)| {
			let code = code(i, choices.len());
			if !code.starts_with(p.prefix.as_slice()) {
				return None;
			}
			let mark = &p.marks[mark];
			let r = anchor(&app.ui, grid, p.viewport.1, bounds, mark)?;
			Some((i, (code, r)))
		})
		.collect::<Vec<_>>();
	for i in 0..labels.len() {
		let (_, (code, r)) = labels[i];
		let edge = labels
			.get(i + 1)
			.filter(|(_, (_, next))| next.y == r.y)
			.map_or(bounds.x + bounds.w, |(_, (_, next))| next.x);
		let (_, (_, label)) = &mut labels[i];
		label.w = (r.w * code.as_bytes().len() as f32)
			.min(edge - r.x)
			.max(r.w);
	}
	let paint = |doc: &mut Document, node, _: &usize, &(code, r): &(Code, Rect)| {
		let text = code.as_str();
		stencil_ui::ui!(patch doc, node => <span>{text}</span>);
		doc.style(node)
			.set(P::Left, r.x - bounds.x)
			.set(P::Top, r.y - bounds.y)
			.set(P::Width, r.w)
			.set(P::Height, r.h)
			.set(P::FontSize, (r.h * 0.65).min(r.w * 1.4 / text.len() as f32));
	};
	app.ui.reconcile_children(
		p.layer,
		labels.iter().map(|&(i, entry)| (p.layer, i, entry)),
		|doc, parent, i, entry| {
			let node = doc.create(Tag::Span);
			doc.append(parent, node);
			paint(doc, node, i, entry);
			node
		},
		paint,
	);
	app.ui.set_state(root, p);
}

/// First visible cell of a link, sized by the grid rather than the label's
/// text.
fn anchor(ui: &Document, grid: &Grid, offset: usize, body: Rect, mark: &Mark) -> Option<Rect> {
	let cell = grid.cell_rect(ui, 0, 0, 1)?;
	let w = cell.w;
	if w <= 0.0 {
		return None;
	}
	mark.rects(ui, grid, offset).find_map(|r| {
		let x = r.x + ((body.x - r.x) / w).ceil().max(0.0) * w;
		(x < r.x + r.w && x + w <= body.x + body.w && r.y < body.y + body.h && r.y + r.h > body.y)
			.then(|| Rect::new(x, r.y, w, r.h))
	})
}

#[derive(Clone, Copy)]
struct Code([u8; 2]);

impl Code {
	fn as_bytes(&self) -> &[u8] {
		if self.0[1] == 0 {
			&self.0[..1]
		} else {
			&self.0
		}
	}

	fn as_str(&self) -> &str {
		std::str::from_utf8(self.as_bytes()).unwrap()
	}

	fn starts_with(self, prefix: &[u8]) -> bool {
		self.as_bytes().starts_with(prefix)
	}
}

const fn code(i: usize, count: usize) -> Code {
	if count <= LETTERS.len() {
		Code([LETTERS[i], 0])
	} else {
		Code([LETTERS[i / LETTERS.len()], LETTERS[i % LETTERS.len()]])
	}
}

/// Capture hints before the focused terminal can encode them for its program.
pub(in crate::view) fn install(ui: &mut Document) {
	let body = ui.body();
	for kind in [EventKind::KeyDown, EventKind::KeyUp] {
		ui.on_capture(body, kind, |doc, ev| {
			let Some(press) = ev.key_press() else { return };
			let key = match press.latin_key() {
				Key::Char(c) => Key::Char(c.to_ascii_lowercase()),
				key => key,
			};
			let root = doc.root();
			let mut held = doc.take_state::<Held>(root).unwrap_or_default();
			let at = held.0.iter().position(|&k| k == key);
			if ev.kind == EventKind::KeyUp {
				if let Some(at) = at {
					held.0.swap_remove(at);
				} else {
					if !held.0.is_empty() {
						doc.set_state(root, held);
					}
					return;
				}
			} else if at.is_none() {
				if doc.state::<Picker>(root).is_none() {
					if !held.0.is_empty() {
						doc.set_state(root, held);
					}
					return;
				}
				held.0.push(key);
				if !press.mods.primary && !press.mods.secondary && !press.mods.alt {
					super::super::defer_tracked(doc, move |app| choose(app, key));
				}
			}
			if !held.0.is_empty() {
				doc.set_state(root, held);
			}
			ev.prevent();
			ev.stop();
		});
	}
	for kind in [EventKind::PointerDown, EventKind::Wheel, EventKind::FocusOut] {
		ui.on_capture(body, kind, move |doc, ev| {
			if kind == EventKind::FocusOut && !doc.has_class(ev.target, "tv-input") {
				return;
			}
			if doc.state::<Picker>(doc.root()).is_some() {
				super::super::defer_tracked(doc, cancel);
			}
		});
	}
}

/// Whether the hint picker, rather than the shell, is taking input.
pub(in crate::view) fn active(ui: &Document) -> bool {
	ui.state::<Picker>(ui.root()).is_some()
}

/// Do not send standalone IME commits or clipboard commands to the terminal
/// while it is showing hints. Ordinary keys are handled in document capture.
pub(in crate::view) fn host_event(app: &Tern, event: &Event) -> bool {
	active(&app.ui) && matches!(event, Event::Text(_) | Event::Preedit { .. } | Event::Command(_))
}

/// A different window may get the held keys' release events.
pub(in crate::view) fn window_blurred(app: &mut Tern) {
	cancel(app);
	app.ui.take_state::<Held>(app.ui.root());
}

fn choose(app: &mut Tern, key: Key) {
	let root = app.ui.root();
	let Some(mut p) = app.ui.take_state::<Picker>(root) else {
		return;
	};
	let place = placement(app, &p);
	if key == Key::Escape || place.is_none() {
		app.ui.remove(p.layer);
		return;
	}
	let target = match (key, p.choices.as_deref()) {
		(Key::Backspace, _) => {
			p.prefix = None;
			None
		},
		(Key::Char(c), Some(choices)) if c.is_ascii_lowercase() => {
			let c = c as u8;
			let typed = p.prefix.map_or(Code([c, 0]), |first| Code([first, c]));
			let mut matches = choices.iter().enumerate().filter_map(|(i, &mark)| {
				let label = code(i, choices.len());
				label.starts_with(typed.as_bytes()).then_some((mark, label))
			});
			match matches.next() {
				Some((mark, label)) if label.as_bytes() == typed.as_bytes() => Some(mark),
				Some(_) => {
					p.prefix = Some(c);
					None
				},
				None => None,
			}
		},
		_ => None,
	};
	if let Some(i) = target
		&& let Some((grid, bounds)) = place
		&& anchor(&app.ui, grid, p.viewport.1, bounds, &p.marks[i]).is_some()
	{
		app.ui.remove(p.layer);
		match (p.mode, p.marks.swap_remove(i).link) {
			(Mode::Open, link) => open_link(app, p.pane, &link),
			(Mode::Copy, Link::Url { url, .. }) => app.ui.copy(url),
			(Mode::Copy, Link::Path { file, .. }) => {
				app.ui.copy(file.path.to_string_lossy().into_owned());
			},
		}
	} else {
		app.ui.set_state(root, p);
		app.edited();
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn dense_viewports_can_select_every_label_without_prefix_ambiguity() {
		for count in [1, LETTERS.len(), LETTERS.len() + 1, CAPACITY] {
			let mut labels = std::collections::BTreeSet::new();
			for i in 0..count {
				assert!(labels.insert(code(i, count).as_str().to_owned()));
			}
			for (a, b) in labels.iter().zip(labels.iter().skip(1)) {
				assert!(!b.starts_with(a));
			}
		}
	}
}

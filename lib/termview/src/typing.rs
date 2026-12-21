//! Keyboard focus and what keys and text typed into the grid do: the input's
//! `keydown` ([`keydown`]) and `input` handlers.
//!
//! Input the host holds back from a program not ready for it
//! ([`TermPolicy::holds`]: Tern's agent still starting) stays in the grid
//! in typing order ([`Held`]), and everything typed after it too, so nothing
//! overtakes it. The text draws at the cursor as an IME composition does.
//! It goes to the program as it would have, keys encoded as the program
//! reads them by then, once the host lets each go ([`release_ready`]), or
//! all of it ahead of input that would overtake it ([`release_held`]: a
//! paste, the keys a terminal turns into signals). Ctrl+C discards it
//! instead, as at a prompt.

use std::mem;

use super::*;

/// Keep the moving end separately from the shell cursor: several repeats
/// can arrive before a remote line editor echoes the first arrow.
#[derive(Clone, Copy)]
pub(super) struct InputSelection {
	anchor: (u16, u16),
	head:   (u16, u16),
}

impl InputSelection {
	/// Screen selections include both endpoint cells, unlike carets.
	fn cells(self, cols: u16) -> Option<((u16, u16), (u16, u16))> {
		let first = self.anchor.min(self.head);
		let last = self.anchor.max(self.head);
		(first != last).then(|| {
			let end = if last.1 == 0 {
				(last.0 - 1, cols - 1)
			} else {
				(last.0, last.1 - 1)
			};
			(first, end)
		})
	}
}

/// The live input caret, not an old prompt still visible in scrollback.
fn prompt_caret(screen: &stencil_term::Screen) -> Option<(u16, u16)> {
	if screen.display_offset() == 0 {
		screen.input_caret()
	} else {
		None
	}
}

impl Typing {
	fn input_selection(&self, screen: &stencil_term::Screen) -> Option<InputSelection> {
		let selection = self.selection?;
		let cells = selection
			.cells(screen.cols())
			.map(|((ar, ac), (br, bc))| ((i64::from(ar), ac), (i64::from(br), bc)));
		(cells == screen.selection_ends()).then_some(selection)
	}

	fn select_input(&mut self, term: &mut Terminal, selection: InputSelection, motion: i32) {
		keys::move_input(term, motion);
		let screen = term.screen_mut();
		if let Some((first, last)) = selection.cells(screen.cols()) {
			screen.select(first, last);
		} else {
			screen.clear_selection();
		}
		self.selection = Some(selection);
	}

	fn clear_input_selection(&mut self, term: &mut Terminal) {
		if self.input_selection(term.screen()).is_some() {
			term.screen_mut().clear_selection();
		}
		self.selection = None;
	}

	/// The shell owns the buffer. Move from the predicted head to the right
	/// edge before erasing, even when the last selection arrows haven't echoed.
	fn erase_input_selection(&mut self, term: &mut Terminal) -> bool {
		let screen = term.screen();
		let Some(selection) = self.input_selection(screen).filter(|s| s.anchor != s.head) else {
			return false;
		};
		let Some(steps) =
			prompt_caret(screen).and_then(|_| screen.input_steps(selection.head, selection.anchor))
		else {
			return false;
		};
		self.clear_input_selection(term);
		keys::move_input(term, steps.max(0));
		term.write(&vec![0x7f; steps.unsigned_abs() as usize]);
		true
	}
}

impl Grid {
	/// Whether the grid's input has keyboard focus.
	pub fn focused(&self, ui: &Document) -> bool {
		ui.focused() == Some(self.typing.input)
	}

	/// Makes the grid one that never takes keyboard focus (a press leaves
	/// focus where it is) nor reports focus changes to its program: keys
	/// for its program reach it some other way (Tern's overlays over a tmux
	/// client, whose keys go to the client).
	pub const fn set_keyless(&mut self, on: bool) {
		self.typing.keyless = on;
	}

	/// Gives the grid keyboard focus (none for a keyless grid,
	/// [`Grid::set_keyless`]).
	pub fn focus(&mut self, ui: &mut Document) {
		if self.typing.keyless {
			return;
		}
		if ui.focused() != Some(self.typing.input) {
			ui.focus(self.typing.input);
		}
		self.cursor.epoch = ui.now;
	}

	/// Marks the composer as one whose sends are answered away from the live
	/// end, such as follow-ups to a side question's note in the transcript:
	/// a plain Return in it keeps the view where it is.
	pub const fn set_composer_stays(&mut self, on: bool) {
		self.editor.stays = on;
	}

	/// Marks the program's keys as kept for what its surface draws, no
	/// editor focused (an ask walking its options): keys move what shows
	/// there, so they keep the view where it is ([`Grid::follows_typing`]).
	pub const fn set_keys_held(&mut self, on: bool) {
		self.editor.held = on;
	}

	/// Whether keys or text the user sends the program tail-lock the view,
	/// so the prompt and what was typed show, as in every terminal: not
	/// while a surface editor or what the surface draws has the keys
	/// ([`Grid::set_keys_held`]). The docked composer is always in view, and
	/// only `sending` from it (a plain Return) follows, as in a chat, unless
	/// its sends are answered elsewhere ([`Grid::set_composer_stays`]); a
	/// field in a block keeps the view on it.
	const fn follows_typing(&self, sending: bool) -> bool {
		self.editor.placement.field.is_none()
			&& !self.editor.held
			&& (!self.at_composer() || (sending && !self.editor.stays))
	}

	/// Sends keys or text the user typed (`sending`: a plain Return) to the
	/// program through `send`: the view follows the live end
	/// ([`Grid::follows_typing`]), or keeps its place, taking back the
	/// terminal's return to the live end for any input
	/// ([`Terminal::write`]), and scrolls a field's caret scrolled out of
	/// view back into it.
	fn send_typed(
		&mut self,
		ui: &mut Document,
		term: &mut Terminal,
		sending: bool,
		send: impl FnOnce(&mut Terminal),
	) {
		self.typing.clear_input_selection(term);
		if self.follows_typing(sending) {
			self.follow();
			send(term);
			return;
		}
		let was = i64::try_from(term.screen().display_offset()).unwrap_or(0);
		send(term);
		let offset = i64::try_from(term.screen().display_offset()).unwrap_or(0);
		if was != offset {
			term.scroll(i32::try_from(was - offset).unwrap_or(0));
		}
		self.reveal_field(ui, term);
	}

	/// Back to the live end for text the host sends the program for the
	/// user (a paste, dropped or picked paths), as typing goes: the view
	/// stays put while the docked composer has the keys.
	pub fn show_input(&mut self, ui: &mut Document, term: &mut Terminal) {
		self.typing.clear_input_selection(term);
		if !self.at_composer() {
			self.scroll_to_end(ui, term);
		}
	}

	/// Sends `bytes` the host's keymap binds to a key the user pressed (Tern's
	/// `text:` bindings: ⌘⌫ as `^U`), as a typed key goes: the view follows
	/// the live end ([`Grid::send_typed`]), the echo predictor takes them as
	/// a keystroke it can't guess, and the cursor stops blinking.
	pub fn type_bytes(&mut self, ui: &mut Document, term: &mut Terminal, bytes: &[u8]) {
		self.type_stroke(ui, term, predict::Stroke::Other, false, |term| term.write(bytes));
	}

	/// Types committed text, replacing a live prompt selection if present.
	pub fn type_text(&mut self, ui: &mut Document, term: &mut Terminal, text: &str) {
		let replaced = !text.contains(char::is_control) && self.typing.erase_input_selection(term);
		let mut chars = text.chars();
		let stroke = match (replaced, chars.next(), chars.next()) {
			(false, Some(ch), None) => predict::Stroke::Char(ch),
			_ => predict::Stroke::Other,
		};
		self.type_stroke(ui, term, stroke, false, |term| term.write(text.as_bytes()));
	}

	/// A key forwarded from another grid. Encode it for this program, not
	/// the one that has focus, without firing the host's input hooks again.
	pub fn type_key(
		&mut self,
		ui: &mut Document,
		term: &mut Terminal,
		key: TermKey,
		mods: Mods,
		base: Option<char>,
	) {
		self.send_typing_key(ui, term, key, mods, base);
		self.cursor.epoch = ui.now;
		self.draw(ui, term);
		self.blink(ui, false);
	}

	fn input_arrow(&self, key: TermKey, mods: Mods) -> Option<bool> {
		if !matches!(key, TermKey::Left | TermKey::Right) {
			return None;
		}
		match mods {
			Mods::SHIFT => Some(false),
			m if m == Mods::CTRL | Mods::SHIFT => Some(true),
			m if m == Mods::ALT | Mods::SHIFT
				&& !matches!(self.options.keyboard, Keyboard::Linux | Keyboard::Windows) =>
			{
				Some(true)
			},
			_ => None,
		}
	}

	fn send_typing_key(
		&mut self,
		ui: &mut Document,
		term: &mut Terminal,
		key: TermKey,
		mods: Mods,
		base: Option<char>,
	) {
		let screen = term.screen();
		if let Some(word) = self.input_arrow(key, mods)
			&& let Some(caret) = prompt_caret(screen)
		{
			let mut selection = self
				.typing
				.input_selection(screen)
				.unwrap_or(InputSelection { anchor: caret, head: caret });
			let right = key == TermKey::Right;
			let step = if word {
				screen.input_word_step(selection.head, right)
			} else {
				screen
					.input_step(selection.head, right)
					.map(|p| (p, if right { 1 } else { -1 }))
			};
			if let Some((head, motion)) = step {
				selection.head = head;
				self
					.typing
					.predict
					.key(predict::Stroke::Other, screen, ui.now);
				self.typing.select_input(term, selection, motion);
			}
			return;
		}
		if mods.is_empty()
			&& matches!(key, TermKey::Backspace | TermKey::Delete)
			&& self.typing.erase_input_selection(term)
		{
			self
				.typing
				.predict
				.key(predict::Stroke::Other, term.screen(), ui.now);
			self.follow();
			return;
		}
		let sending = key == TermKey::Enter && mods == Mods::EMPTY;
		self
			.typing
			.predict
			.key(stroke(key, mods), term.screen(), ui.now);
		self.send_typed(ui, term, sending, |term| send_key(term, key, mods, base));
	}

	/// Selects the command line of a visible integrated prompt, including an
	/// empty line. False when the terminal is not editing such a line.
	pub fn select_prompt(&mut self, ui: &mut Document, term: &mut Terminal) -> bool {
		let screen = term.screen();
		let (Some(caret), Some(start), Some(end)) =
			(prompt_caret(screen), screen.input_start(), screen.input_end())
		else {
			return false;
		};
		let from = self
			.typing
			.input_selection(screen)
			.map_or(caret, |s| s.head);
		let Some(motion) = screen.input_steps(from, end).filter(|&n| n >= 0) else {
			return false;
		};
		self
			.typing
			.predict
			.key(predict::Stroke::Other, screen, ui.now);
		self
			.typing
			.select_input(term, InputSelection { anchor: start, head: end }, motion);
		self.draw(ui, term);
		true
	}

	fn type_stroke(
		&mut self,
		ui: &mut Document,
		term: &mut Terminal,
		stroke: predict::Stroke,
		sending: bool,
		send: impl FnOnce(&mut Terminal),
	) {
		self.typing.predict.key(stroke, term.screen(), ui.now);
		self.send_typed(ui, term, sending, send);
		self.cursor.epoch = ui.now;
		self.draw(ui, term);
		self.blink(ui, false);
	}

	/// Sets the link to a far-away program for predictive local echo
	/// ([`predict`]); `None` (a local program) turns it off.
	pub fn set_echo(&mut self, echo: Option<predict::Echo>) {
		self.typing.predict.set_echo(echo);
	}

	/// Whether the grid holds typing for its program ([`release_held`]).
	pub const fn holds(&self) -> bool {
		!self.typing.held.is_empty()
	}

	/// The held typing drawn at the cursor: the text typed since the last
	/// held Return, ⌫ erasing as it goes (other keys draw nothing).
	pub(crate) fn held_line(&self) -> String {
		let held = &self.typing.held;
		let start = held
			.iter()
			.rposition(|h| matches!(h, Held::Key { key: TermKey::Enter, .. }))
			.map_or(0, |at| at + 1);
		let mut line = String::new();
		for h in held.range(start..) {
			match h {
				Held::Text(text) => line.push_str(text),
				Held::Key { key: TermKey::Backspace, .. } => {
					let last = xutf::graphemes_str(&line).next_back().map_or(0, str::len);
					line.truncate(line.len() - last);
				},
				Held::Key { .. } => {},
			}
		}
		line
	}
}

/// Typing a grid holds for its program ([`TermPolicy::holds`]).
#[derive(Clone, Debug)]
pub enum Held {
	/// Text typed or committed by an input method.
	Text(String),
	/// A key, encoded for the program as it reads keys once released.
	Key {
		/// The key.
		key:  TermKey,
		/// Its modifiers.
		mods: Mods,
		/// The US key at its position ([`send_key`]).
		base: Option<char>,
	},
}

impl Held {
	/// What it is to the host as it goes ([`TermPolicy::sending`]).
	const fn sending(&self) -> Sending<'_> {
		match self {
			Self::Text(text) => Sending::Text(text.as_str()),
			Self::Key { key, mods, base } => Sending::Key(*key, *mods, *base),
		}
	}
}

/// Whether a terminal turns `key` with `mods` into a signal or end of input
/// (Ctrl+C, Ctrl+D, Ctrl+Z, Ctrl+\): never held, so a program that never
/// starts can still be stopped.
fn signals(key: TermKey, mods: Mods) -> bool {
	mods == Mods::CTRL && matches!(key, TermKey::Char('c' | 'd' | 'z' | '\\'))
}

/// Takes `input` for grid `root`'s program before it
/// goes: holds it while the grid holds anything (so it never overtakes what
/// waits) or the host holds it ([`TermPolicy::holds`]); Ctrl+C over held
/// typing discards it. A paste and the other keys that signal go on, after
/// what was held ([`release_held`]). True when it does not go on now.
fn hold(doc: &mut Document, root: NodeId, input: Sending<'_>) -> bool {
	let holding = doc.state::<GridNode>(root).is_some_and(|n| n.grid.holds());
	match input {
		Sending::Key(TermKey::Char('c'), Mods::CTRL, _) if holding => {
			if let Some(node) = doc.state_mut::<GridNode>(root) {
				node.grid.typing.held.clear();
			}
			return true;
		},
		Sending::Key(key, mods, _) if signals(key, mods) => {
			release_held(doc, root);
			return false;
		},
		Sending::Paste(_) => {
			release_held(doc, root);
			return false;
		},
		Sending::Text(_) | Sending::Key(..) => {},
	}
	if !holding
		&& !policy(doc, root)
			.holds
			.as_ref()
			.is_some_and(|f| f(doc, root, input))
	{
		return false;
	}
	let Some(node) = doc.state_mut::<GridNode>(root) else {
		return false;
	};
	let held = &mut node.grid.typing.held;
	match input {
		Sending::Text(text) => match held.back_mut() {
			Some(Held::Text(line)) => line.push_str(text),
			_ => held.push_back(Held::Text(text.to_owned())),
		},
		Sending::Key(key, mods, base) => held.push_back(Held::Key { key, mods, base }),
		Sending::Paste(_) => {},
	}
	true
}

/// Draws grid `root` after its held typing changed ([`hold`]): the text shows
/// at the cursor.
fn show_held(doc: &mut Document, root: NodeId) {
	lend(doc, root, |grid, ui, term| {
		if let Some(term) = term {
			grid.cursor.epoch = ui.now;
			grid.draw(ui, term);
			grid.blink(ui, false);
		}
	});
	doc.emit(root, TermAction::Typed);
}

/// Sends `held` to grid `root`'s program as it would have gone when typed:
/// through [`TermPolicy::sending`], keys encoded as the program reads
/// them now; false when the program is gone.
fn send_held(doc: &mut Document, root: NodeId, held: &Held) -> bool {
	if let Some(f) = policy(doc, root).sending.as_ref() {
		f(doc, root, held.sending());
	}
	let mut ok = false;
	lend(doc, root, |grid, ui, term| {
		let Some(term) = term else {
			return;
		};
		match held {
			Held::Text(text) => {
				grid.send_typed(ui, term, false, |term| term.write(text.as_bytes()));
			},
			&Held::Key { key, mods, base } => {
				let sending = key == TermKey::Enter && mods == Mods::EMPTY;
				grid.send_typed(ui, term, sending, |term| send_key(term, key, mods, base));
			},
		}
		ok = true;
	});
	ok
}

/// Redraws grid `root` after held typing went to its program: what is left
/// shows at the cursor, and the echo predictor guesses nothing of it.
fn sent_held(doc: &mut Document, root: NodeId) {
	lend(doc, root, |grid, ui, term| {
		if let Some(term) = term {
			grid
				.typing
				.predict
				.key(predict::Stroke::Other, term.screen(), ui.now);
			grid.draw(ui, term);
		}
	});
}

/// Sends grid `root`'s program the held typing the host lets go.
///
/// [`TermPolicy::holds`] is asked of each, oldest first, up to the first
/// it still holds. Hosts call it when what they wait on may have come
/// (Tern: after every frame).
pub fn release_ready(doc: &mut Document, root: NodeId) {
	let mut sent = false;
	while let Some(first) = doc
		.state::<GridNode>(root)
		.and_then(|n| n.grid.typing.held.front().cloned())
	{
		if policy(doc, root)
			.holds
			.as_ref()
			.is_some_and(|f| f(doc, root, first.sending()))
		{
			break;
		}
		if let Some(node) = doc.state_mut::<GridNode>(root) {
			node.grid.typing.held.pop_front();
		}
		sent = true;
		if !send_held(doc, root, &first) {
			return;
		}
	}
	if sent {
		sent_held(doc, root);
	}
}

/// Sends grid `root`'s program all the typing it held, in typing order.
///
/// Whether or not the host still holds it: ahead of input that would
/// overtake it, such as a paste or a keybind's bytes the host sends itself.
pub fn release_held(doc: &mut Document, root: NodeId) {
	let held = match doc.state_mut::<GridNode>(root) {
		Some(node) if node.grid.holds() => mem::take(&mut node.grid.typing.held),
		_ => return,
	};
	for h in &held {
		if !send_held(doc, root, h) {
			return;
		}
	}
	sent_held(doc, root);
}

/// The input's keydown: sends terminal keys (consuming them so the app's
/// shortcuts don't fire), copies on ⌘C (Ctrl+Shift+C on PCs) and leaves text
/// to the text input.
///
/// Without a running program every key is left to the app.
///
/// A host whose own control inside a surface holds the keyboard over grid
/// `root` (Tern's chat tray) passes the keys it leaves through here: a key
/// that went to the program, or to the text input, comes back stopped, and
/// the host gives the input the keyboard back for what follows.
pub fn keydown(doc: &mut Document, root: NodeId, ev: &mut Event) {
	let Some(pressed) = ev.key_press() else {
		return;
	};
	let p = policy(doc, root);
	let mut scope = KeyScope::Terminal;
	let pages = p.pages.as_ref().is_some_and(|f| f(doc, root));
	let mut computed_press = None;
	lend(doc, root, |grid, ui, term| {
		let Some(term) = term else {
			return;
		};
		let composing = ui.node(grid.typing.input).input().preedit().is_some();
		let option = grid.options.option_as_alt.unwrap_or_else(|| {
			if ev.mods.alt {
				OptionAsAlt::for_layout(
					ui.host_config()
						.caps
						.keyboard_layout
						.map(Atom::text)
						.as_deref(),
				)
			} else {
				OptionAsAlt::Off
			}
		});
		let kitty = term.screen().key_flags() != 0;
		let p = press(grid.options.keyboard, &pressed, composing, option, kitty);
		if let Press::Send(key, mods) = p
			&& grid.input_arrow(key, mods) == Some(true)
			&& prompt_caret(term.screen()).is_some()
		{
			scope = KeyScope::PromptWordSelection;
		}
		let p = if pages || term.screen().at_prompt() {
			page_scrollback(p)
		} else {
			p
		};
		// On the alternate screen this goes to the program too, through
		// the same host policy as any other key.
		computed_press = Some(match p {
			Press::Page(dir) if term.screen().alt_screen() => {
				let key = if dir > 0 {
					TermKey::PageUp
				} else {
					TermKey::PageDown
				};
				Press::Send(key, Mods::SHIFT)
			},
			_ => p,
		});
	});
	if p
		.keeps
		.as_ref()
		.is_some_and(|f| f(doc, root, &pressed, scope))
	{
		return;
	}
	let Some(press) = computed_press else {
		return;
	};
	if let Press::Send(key, mods) = press {
		let sending = Sending::Key(key, mods, pressed.us_char());
		if hold(doc, root, sending) {
			ev.prevent();
			ev.stop();
			show_held(doc, root);
			return;
		}
		if let Some(f) = policy(doc, root).sending.as_ref() {
			f(doc, root, sending);
		}
	}
	let typed = !matches!(press, Press::Copy);
	let mut handled = false;
	let mut stop_only = false;
	lend(doc, root, |grid, ui, mut term| {
		match press {
			Press::App => return,
			Press::Text => {
				stop_only = true;
				return;
			},
			Press::Copy => {
				if !grid.copy(ui, term.as_deref()) {
					return;
				}
			},
			Press::Send(key, mods) => {
				if let Some(term) = term.as_deref_mut() {
					grid.send_typing_key(ui, term, key, mods, pressed.us_char());
				}
			},
			Press::Page(dir) => {
				if let Some(term) = term.as_deref_mut() {
					let page = i32::from(term.screen().rows().saturating_sub(1).max(1));
					grid.scroll_by(ui, term, dir * page);
				}
			},
		}
		handled = true;
		grid.cursor.epoch = ui.now;
		if let Some(term) = term {
			grid.draw(ui, term);
		}
		grid.blink(ui, false);
	});
	if stop_only {
		ev.stop();
		return;
	}
	if !handled {
		return;
	}
	ev.prevent();
	ev.stop();
	if typed {
		doc.emit(root, TermAction::Typed);
	}
}

/// Whether text the input committed goes to the program as a paste
/// ([`TermPolicy::custom_paste`] / [`TermAction::Paste`]) rather than as
/// typed: several characters holding a line break or another control
/// character, which a program could run as keys. Anything else is typing,
/// an input method's committed word or dictated sentence too, written at
/// once and so in order with the keys around it: a paste may reach the
/// program later (one that reads pastes itself asks for the text first),
/// and a space typed after a word would land before it.
pub fn commits_as_paste(text: &str) -> bool {
	let mut chars = text.chars();
	chars.next().is_some() && chars.next().is_some() && text.contains(char::is_control)
}

/// The input's `input`: writes what the text input committed (typed text
/// as is, several characters with a line break or control character as a
/// paste, [`commits_as_paste`]) and empties it.
pub fn input(doc: &mut Document, root: NodeId, ev: &Event) {
	if doc.state::<GridNode>(root).is_none() {
		return;
	}
	let text = doc.input_value(ev.target).to_owned();
	if text.is_empty() {
		return;
	}
	doc.set_input_value(ev.target, "");
	let paste = commits_as_paste(&text);
	let sending = if paste {
		Sending::Paste(&text)
	} else {
		Sending::Text(&text)
	};
	// Before the host's own editing: text typed while something is held
	// waits behind it.
	if hold(doc, root, sending) {
		show_held(doc, root);
		return;
	}
	let p = policy(doc, root);
	if p.take_text.as_ref().is_some_and(|f| f(doc, root, &text)) {
		return;
	}
	if let Some(f) = p.sending.as_ref() {
		f(doc, root, sending);
	}
	let custom_paste = p.custom_paste;
	let mut pasted = false;
	let ran = lend(doc, root, |grid, ui, term| {
		if let Some(term) = term {
			if !paste {
				grid.type_text(ui, term, &text);
				return;
			}
			grid
				.typing
				.predict
				.key(predict::Stroke::Other, term.screen(), ui.now);
			if custom_paste {
				pasted = true;
			} else {
				term.paste(&text, Vec::new());
				grid.show_input(ui, term);
				grid.draw(ui, term);
			}
		}
		grid.cursor.epoch = ui.now;
		grid.blink(ui, false);
	});
	if !ran {
		return;
	}
	if pasted {
		doc.emit(root, TermAction::Paste(text));
	}
	doc.emit(root, TermAction::Typed);
}

/// What a key sent to the program means to the echo predictor.
const fn stroke(key: TermKey, mods: Mods) -> predict::Stroke {
	if !mods.is_empty() {
		return predict::Stroke::Other;
	}
	match key {
		TermKey::Backspace => predict::Stroke::Backspace,
		TermKey::Left => predict::Stroke::Left,
		TermKey::Right => predict::Stroke::Right,
		TermKey::Enter => predict::Stroke::Enter,
		_ => predict::Stroke::Other,
	}
}

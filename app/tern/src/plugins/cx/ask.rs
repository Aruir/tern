//! `cx:pick` and `cx:prompt`: Tern's quick picker over the focused pane,
//! asking the user to choose one of a plugin's items or to type a line
//! ([`picker::ask`]). Each returns an awaitable the answer settles: the
//! chosen item (the very table passed in) or the typed text, `nil` when the
//! user dismissed the picker or the plugin took the question back with
//! `cx:dismiss`.

use mlua::{AnyUserData, Lua, Table, UserDataMethods, Value};
use tern_icons::Icon;
use tern_plugins::vm::Awaitable;

use super::{Cx, borrow};
use crate::view::{
	Tern,
	picker::{self, Answer, Ask, Item, Question, Ticket},
};

/// Registers `pick`, `prompt` and `dismiss` on the window `cx`.
pub(super) fn methods<'a, M: UserDataMethods<Cx<'a>>>(methods: &mut M) {
	methods.add_method("pick", |lua, cx, opts: Table| {
		let icon = icon(Some(&opts))?;
		let list: Table = opts.get::<Option<Table>>("items")?.ok_or_else(|| {
			mlua::Error::runtime(
				stencil_i18n::tr!("cli.plugins_cx_ask.cx_pick_items_is_missing").into_owned(),
			)
		})?;
		let mut items = Vec::new();
		let mut tables = Vec::new();
		for (n, value) in list.sequence_values::<Value>().enumerate() {
			let Value::Table(table) = value? else {
				return Err(mlua::Error::runtime(stencil_i18n::tr!(
					"cli.plugins_cx_ask.cx_pick_item_is_not_a_table",
					value_1 = stencil_i18n::Arg::display(&(n + 1)),
				)));
			};
			let label = table.get::<Option<String>>("label")?.ok_or_else(|| {
				mlua::Error::runtime(stencil_i18n::tr!(
					"cli.plugins_cx_ask.cx_pick_item_has_no_label",
					value_1 = stencil_i18n::Arg::display(&(n + 1)),
				))
			})?;
			items.push(Item {
				label,
				detail: table.get::<Option<String>>("detail")?.unwrap_or_default(),
				group: table.get::<Option<String>>("group")?.unwrap_or_default(),
				icon: named(table.get("icon")?).unwrap_or(icon),
				current: table.get::<Option<bool>>("current")?.unwrap_or(false),
			});
			tables.push(table);
		}
		if items.is_empty() {
			return Err(mlua::Error::runtime(
				stencil_i18n::tr!("cli.plugins_cx_ask.cx_pick_items_is_empty").into_owned(),
			));
		}
		let ask = Ask {
			placeholder: text(Some(&opts), "placeholder")?.unwrap_or_default(),
			icon,
			action: text(Some(&opts), "action")?.unwrap_or_else(|| String::from("select")),
			question: Question::Items(items),
		};
		let mut app = borrow(&cx.app)?;
		show(lua, &mut app, "pick", ask, move |_, answer| {
			Ok(match answer {
				Some(Answer::Item(i)) => tables.get(i).cloned().map_or(Value::Nil, Value::Table),
				_ => Value::Nil,
			})
		})
	});
	methods.add_method("prompt", |lua, cx, opts: Option<Table>| {
		let opts = opts.as_ref();
		let ask = Ask {
			placeholder: text(opts, "placeholder")?.unwrap_or_default(),
			icon:        icon(opts)?,
			action:      text(opts, "action")?.unwrap_or_else(|| String::from("confirm")),
			question:    Question::Text(text(opts, "value")?.unwrap_or_default()),
		};
		let mut app = borrow(&cx.app)?;
		show(lua, &mut app, "prompt", ask, |lua, answer| match answer {
			Some(Answer::Text(text)) => lua.create_string(text).map(Value::String),
			_ => Ok(Value::Nil),
		})
	});
	methods.add_method("dismiss", |_, cx, question: AnyUserData| {
		// Anything but an awaitable raises; one that asked nothing has no
		// ticket.
		question.borrow::<Awaitable>()?;
		let Some(ticket) = question.user_value::<Option<u64>>()? else {
			return Ok(false);
		};
		let mut app = borrow(&cx.app)?;
		Ok(picker::withdraw(&mut app, Ticket(ticket)))
	});
}

/// Shows `ask` and returns an awaitable of `kind` that its answer settles
/// with what `value` makes of it. The awaitable's user value is the
/// question's [`Ticket`]: its own id is unique only within its VM.
fn show(
	lua: &Lua,
	app: &mut Tern,
	kind: &'static str,
	ask: Ask,
	value: impl FnOnce(&Lua, Option<Answer>) -> mlua::Result<Value> + 'static,
) -> mlua::Result<AnyUserData> {
	let data = Awaitable::hold(lua, kind)?;
	let id = data.borrow::<Awaitable>()?.id;
	let lua = lua.clone();
	let Ticket(ticket) = picker::ask(app, ask, move |answer| {
		let result = value(&lua, answer).map_err(|e| e.to_string());
		Awaitable::settle(&lua, id, result);
	});
	data.set_user_value(ticket)?;
	Ok(data)
}

/// Option `key` of `opts`, a string when given.
fn text(opts: Option<&Table>, key: &str) -> mlua::Result<Option<String>> {
	opts.map_or(Ok(None), |opts| opts.get(key))
}

/// The field's icon `opts` names; unknown or absent: `puzzle`, as for a
/// `tern.command` row.
fn icon(opts: Option<&Table>) -> mlua::Result<Icon> {
	Ok(named(text(opts, "icon")?).unwrap_or(Icon::Puzzle))
}

/// The Tern icon called `name`.
fn named(name: Option<String>) -> Option<Icon> {
	tern_surface::icons::named(&name?)
}

#[cfg(test)]
mod tests {
	use std::{path::PathBuf, time::Duration};

	use mlua::{AnyUserData, MultiValue, Value};
	use tern_plugins::{
		clock::Clock,
		vm::{Awaitable, Context, Owner, Profile, Setup, Vm},
	};

	use super::super::{Caller, scoped};
	use crate::{
		session::Session,
		settings::Settings,
		view::{Tern, picker},
	};

	/// The handlers' budget. Not the window's 50 ms
	/// ([`Context::budget`]): the first question lays out the never-drawn
	/// headless window (~25 ms idle), which a loaded test run pushes past
	/// it, failing the call with "exceeded 50 ms".
	const BUDGET: Duration = Duration::from_secs(10);

	struct Dir(PathBuf);
	impl Drop for Dir {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}

	/// A window VM and a headless window without panes.
	fn setup(name: &str) -> (Dir, Vm, Tern) {
		let dir = Dir(std::env::temp_dir().join(format!("tern-ask-{name}-{}", std::process::id())));
		std::fs::create_dir_all(&dir.0).expect("VM dir");
		let vm = Vm::new(Setup {
			context: Context::Window,
			owner:   Owner {
				id: "test".into(),
				name: "Test".into(),
				dir: dir.0.clone(),
				..Owner::default()
			},
			data:    dir.0.join("data"),
			wake:    stencil_thread::Wake::Noop,
			clock:   Clock::default(),
			profile: Profile::Plugin,
		})
		.expect("VM");
		let app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		(dir, vm, app)
	}

	/// Runs `code` as a plugin handler with `cx` in scope, under [`BUDGET`].
	fn run<R: mlua::FromLuaMulti>(vm: &Vm, app: &mut Tern, code: &str) -> Result<R, String> {
		vm.call("test", BUDGET, |lua| {
			scoped(lua, app, &Caller::Plugin(String::from("test")), |cx| {
				lua.globals().set("cx", cx)?;
				lua.load(code).eval::<R>()
			})
		})
		.map_err(|failure| failure.to_string())
	}

	/// The settled answer of awaitable `data`: `None` while it waits.
	fn answer(vm: &Vm, data: &AnyUserData) -> Option<Value> {
		let id = data.borrow::<Awaitable>().expect("awaitable").id;
		vm.outcome(id)
			.map(|result| result.expect("questions never fail"))
	}

	#[test]
	fn a_pick_answers_with_the_chosen_items_own_table_and_dismissals_with_nil() {
		let (_dir, vm, mut app) = setup("pick");
		let pick = r#"return cx:pick({ items = {
			{ label = "origin" },
			{ label = "upstream", url = "upstream.git" },
		} })"#;
		let data: AnyUserData = run(&vm, &mut app, pick).expect("pick");
		assert!(picker::is_open(&app));
		assert!(answer(&vm, &data).is_none(), "nothing chosen yet");
		// Filtering leaves the second item as the first row: the answer is
		// the item, not the row's position.
		picker::set_query(&mut app, "up");
		picker::choose_selected(&mut app, false);
		assert!(!picker::is_open(&app));
		let Some(Value::Table(item)) = answer(&vm, &data) else {
			panic!("the chosen item");
		};
		assert_eq!(item.get::<String>("url").expect("url"), "upstream.git");

		let data: AnyUserData = run(&vm, &mut app, pick).expect("pick");
		picker::cancel(&mut app);
		assert!(matches!(answer(&vm, &data), Some(Value::Nil)), "Esc answers nil");
	}

	#[test]
	fn a_prompt_answers_with_the_typed_text_and_nil_once_another_question_replaces_it() {
		let (_dir, vm, mut app) = setup("prompt");
		let first: AnyUserData =
			run(&vm, &mut app, r#"return cx:prompt({ value = "feature/" })"#).expect("prompt");
		let second: AnyUserData = run(&vm, &mut app, "return cx:prompt()").expect("prompt");
		assert!(matches!(answer(&vm, &first), Some(Value::Nil)), "one question at a time");
		picker::set_query(&mut app, "feature/ask");
		picker::choose_selected(&mut app, false);
		let Some(Value::String(text)) = answer(&vm, &second) else {
			panic!("the typed text");
		};
		assert_eq!(text.to_str().expect("utf-8"), "feature/ask");
	}

	/// Asks `code` from a handler that counts the question's callbacks in
	/// `settled`, and keeps its awaitable as the global `name`.
	fn ask(vm: &Vm, app: &mut Tern, name: &str, code: &str) -> AnyUserData {
		run(
			vm,
			app,
			&format!(
				"{name} = {code}
				settled = settled or 0
				{name}:next(function(answer) settled += 1; last = answer end)
				return {name}"
			),
		)
		.expect(code)
	}

	/// How often the callbacks of [`ask`] ran so far, and whether the last
	/// got nil.
	fn settled(vm: &Vm, app: &mut Tern) -> (u32, bool) {
		for ready in vm.ready() {
			ready
				.func
				.call::<()>(MultiValue::from_vec(ready.args))
				.expect("callback");
		}
		run(vm, app, "return settled, last == nil").expect("count")
	}

	const PICK: &str = "cx:pick({ items = { { label = 'origin' }, { label = 'upstream' } } })";

	#[test]
	fn dismissing_a_showing_question_settles_it_once_with_nil() {
		let (_dir, vm, mut app) = setup("dismiss");
		for (n, code) in [(1, PICK), (2, "cx:prompt({ value = 'draft' })")] {
			let data = ask(&vm, &mut app, "a", code);
			picker::set_query(&mut app, "o");
			assert!(run::<bool>(&vm, &mut app, "return cx:dismiss(a)").expect("dismiss"), "{code}");
			assert!(!picker::is_open(&app), "{code}");
			assert!(matches!(answer(&vm, &data), Some(Value::Nil)), "{code}: nothing submitted");
			assert!(!run::<bool>(&vm, &mut app, "return cx:dismiss(a)").expect("again"), "{code}");
			assert_eq!(settled(&vm, &mut app), (n, true), "{code}");
		}
	}

	#[test]
	fn dismissing_a_settled_question_leaves_the_picker_that_followed_it() {
		let (_dir, vm, mut app) = setup("stale");
		ask(&vm, &mut app, "a", PICK);
		let b = ask(&vm, &mut app, "b", "cx:prompt()");
		picker::set_query(&mut app, "typed");
		let focused = app.ui.focused();
		assert!(focused.is_some());
		assert!(!run::<bool>(&vm, &mut app, "return cx:dismiss(a)").expect("replaced"));
		assert!(picker::is_open(&app));
		assert_eq!(app.ui.focused(), focused, "the newer question keeps the keyboard");
		assert!(answer(&vm, &b).is_none());
		picker::choose_selected(&mut app, false);
		assert!(matches!(answer(&vm, &b), Some(Value::String(text)) if text == "typed"));

		// An answered question, then Tern's own picker.
		picker::open_style(&mut app);
		assert!(!run::<bool>(&vm, &mut app, "return cx:dismiss(b)").expect("answered"));
		assert!(picker::is_open(&app));
	}

	#[test]
	fn dismissing_reaches_no_other_plugin_or_window() {
		let (_dir, vm, mut app) = setup("mine");
		let (_other_dir, other, mut elsewhere) = setup("other");
		// Both VMs number their awaitables alike.
		let mine = ask(&vm, &mut app, "a", PICK);
		let theirs = ask(&other, &mut elsewhere, "a", PICK);
		let id = |data: &AnyUserData| data.borrow::<Awaitable>().expect("awaitable").id;
		assert_eq!(id(&mine), id(&theirs));
		assert!(run::<bool>(&vm, &mut app, "return cx:dismiss(a)").expect("dismiss"));
		assert!(picker::is_open(&elsewhere), "the other window still asks");
		assert!(answer(&other, &theirs).is_none());

		// The other plugin asks in this window too; the stale handle has its
		// question's id but not its question.
		let theirs = ask(&other, &mut app, "b", PICK);
		assert!(!run::<bool>(&vm, &mut app, "return cx:dismiss(a)").expect("stale"));
		assert!(picker::is_open(&app));
		assert!(answer(&other, &theirs).is_none());
	}

	#[test]
	fn dismissing_what_asked_nothing_closes_nothing() {
		let (_dir, vm, mut app) = setup("foreign");
		ask(&vm, &mut app, "a", PICK);
		assert!(!run::<bool>(&vm, &mut app, "return cx:dismiss(tern.sleep(1))").expect("sleep"));
		for code in ["cx:dismiss(cx)", "cx:dismiss(1)", "cx:dismiss()"] {
			run::<()>(&vm, &mut app, code).expect_err(code);
		}
		assert!(picker::is_open(&app));
	}

	#[test]
	fn a_pick_without_labeled_items_raises_and_shows_nothing() {
		let (_dir, vm, mut app) = setup("invalid");
		for (code, error) in [
			("cx:pick({ items = {} })", "cx:pick: items is empty"),
			(
				"cx:pick({ items = { { label = 'a' }, { detail = 'b' } } })",
				"cx:pick: item 2 has no label",
			),
			("cx:pick({})", "cx:pick: items is missing"),
		] {
			let failure = run::<()>(&vm, &mut app, code).expect_err(code);
			assert!(failure.contains(error), "{code}: {failure}");
			assert!(!picker::is_open(&app), "{code}");
		}
	}
}

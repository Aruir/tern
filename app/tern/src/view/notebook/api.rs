//! The shared window API for notebook cells, their file and asynchronous
//! kernel work.

use std::time::{Duration, Instant};

use mlua::{AnyUserData, Lua};
use serde_json::{Value, json};
use stencil_i18n::tr;
use stencil_notebook::{
	CellKind, Output,
	export::{html, python},
};

use super::{
	NotebookView, Phase, io, kernel,
	model::{Cell, Model, Run},
};
use crate::{
	plugins::{NotebookInput, pending},
	session::Pane,
	view::{Tern, services::Capability},
};

/// How long a reload may take before it fails: a file its host can't read
/// again answers nothing.
const RELOAD_WAIT: Duration = Duration::from_secs(30);

/// What [`export`] writes a notebook as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
	/// The notebook file a save would write.
	Ipynb,
	/// A Python script.
	Python,
	/// A static HTML page.
	Html,
}

/// A loaded notebook, or the reason it cannot be used yet.
fn view(app: &Tern, id: u64) -> Result<&NotebookView, String> {
	let view = app
		.stage
		.registered::<NotebookView>(id)
		.ok_or_else(|| tr!("blocks.notebook.no_notebook_in_that_block").into_owned())?;
	match &view.phase {
		Phase::Ready => Ok(view),
		Phase::Loading => Err(tr!("blocks.notebook.notebook_is_still_loading").into_owned()),
		Phase::Failed(message) => Err(message.clone()),
	}
}

/// A loaded notebook's model.
fn model(app: &Tern, id: u64) -> Result<&Model, String> {
	view(app, id)?
		.model
		.as_ref()
		.ok_or_else(|| tr!("blocks.notebook.notebook_is_still_loading").into_owned())
}

/// A loaded notebook's mutable model.
fn model_mut(app: &mut Tern, id: u64) -> Result<&mut Model, String> {
	view(app, id)?;
	app.stage
		.registered_mut::<NotebookView>(id)
		.and_then(|v| v.model.as_mut())
		.ok_or_else(|| tr!("blocks.notebook.notebook_is_still_loading").into_owned())
}

/// The complete output value, including rich MIME bundles and tracebacks.
fn output(output: &Output) -> Value {
	match output {
		Output::Stream { name, text } => {
			json!({ "type": "stream", "name": name.name(), "text": text })
		},
		Output::DisplayData { data, metadata, display_id } => json!({
			"type": "display_data", "data": data.0, "metadata": metadata,
			"display_id": display_id,
		}),
		Output::ExecuteResult { count, data, metadata } => json!({
			"type": "execute_result", "count": count, "data": data.0, "metadata": metadata,
		}),
		Output::Error { ename, evalue, traceback } => json!({
			"type": "error", "ename": ename, "evalue": evalue, "traceback": traceback,
		}),
	}
}

/// A cell snapshot with a stable window-local key and full outputs.
fn cell(cell: &Cell) -> Value {
	json!({
		"id": cell.key, "nbformat_id": cell.id, "kind": cell.kind.name(),
		"source": cell.source(), "count": cell.count,
		"state": match cell.run {
			Run::Idle => "idle", Run::Queued => "queued", Run::Running(_) => "running",
		},
		"outputs": cell.outputs.items().iter().map(|item| output(&item.output)).collect::<Vec<_>>(),
	})
}

/// Every cell in document order, with stable ids, source and complete outputs.
pub fn cells(app: &Tern, id: u64) -> Result<Value, String> {
	Ok(Value::Array(model(app, id)?.cells.iter().map(cell).collect()))
}

/// Where the notebook stands: its file, unsaved changes and selection. A
/// loading or failed one answers too, without cells.
pub fn info(app: &Tern, id: u64) -> Result<NotebookInput, String> {
	super::plugin_input(app, id)
		.ok_or_else(|| tr!("blocks.notebook.no_notebook_in_that_block").into_owned())
}

/// The notebook as it shows, unsaved changes included, written as `format`
/// on a worker.
pub fn export(lua: &Lua, app: &mut Tern, id: u64, format: Format) -> mlua::Result<AnyUserData> {
	view(app, id).map_err(mlua::Error::runtime)?;
	let nb = io::notebook_of(app, id).ok_or_else(|| {
		mlua::Error::runtime(tr!("blocks.notebook.notebook_is_still_loading").into_owned())
	})?;
	let title = (format == Format::Html).then(|| {
		app.session
			.pane(id)
			.and_then(Pane::notebook)
			.and_then(|block| block.path.file_stem())
			.map_or_else(|| String::from("Notebook"), |stem| stem.to_string_lossy().into_owned())
	});
	let wake = app.service_wake(Capability::Plugins);
	let (tx, rx) = flume::bounded(1);
	stencil_thread::pool(stencil_thread::Qos::User).spawn(move || {
		let text = match format {
			Format::Ipynb => nb.to_json(),
			Format::Python => python(&nb),
			Format::Html => html(&nb, title.as_deref().unwrap_or_default()),
		};
		if tx.send(text).is_ok() {
			wake.wake();
		}
	});
	pending::hold(lua, app, "notebook export", None, move |_, _| match rx.try_recv() {
		Ok(text) => Some(Ok(Value::String(text))),
		Err(flume::TryRecvError::Empty) => None,
		// The worker panicked: its log says why.
		Err(flume::TryRecvError::Disconnected) => {
			Some(Err(tr!("blocks.notebook.couldn_t_export_the_notebook").into_owned()))
		},
	})
}

/// Saves the notebook to its file without asking anything, once a save
/// already in flight ended. Fails on an untitled notebook, on unsaved
/// changes another view holds and on a file changed on disk.
pub fn save(lua: &Lua, app: &mut Tern, id: u64) -> mlua::Result<AnyUserData> {
	view(app, id).map_err(mlua::Error::runtime)?;
	let mut writing = None;
	pending::hold(lua, app, "notebook save", None, move |app, _| {
		let Some(ended) = &writing else {
			if let Err(message) = view(app, id) {
				return Some(Err(message));
			}
			if !io::saving(app, id) {
				match io::save_unasked(app, id) {
					Ok(ended) => writing = Some(ended),
					Err(message) => return Some(Err(message)),
				}
			}
			return None;
		};
		match ended.try_recv() {
			Ok(result) => Some(result.map(|()| Value::Null)),
			Err(flume::TryRecvError::Empty) => None,
			Err(flume::TryRecvError::Disconnected) => {
				Some(Err(tr!("blocks.notebook.no_notebook_in_that_block").into_owned()))
			},
		}
	})
}

/// Reads the notebook's file again, once a save in flight ended, and
/// completes when the cells are the disk's (kept, keys included, when it
/// holds what they do). Fails rather than drop unsaved changes.
pub fn reload(lua: &Lua, app: &mut Tern, id: u64) -> mlua::Result<AnyUserData> {
	view(app, id).map_err(mlua::Error::runtime)?;
	let mut since = None;
	let deadline = Some(Instant::now() + RELOAD_WAIT);
	pending::hold(lua, app, "notebook reload", deadline, move |app, _| {
		let Some(since) = since else {
			if let Err(message) = view(app, id) {
				return Some(Err(message));
			}
			if !io::saving(app, id) {
				match io::reload_unasked(app, id) {
					Ok(seq) => since = Some(seq),
					Err(message) => return Some(Err(message)),
				}
			}
			return None;
		};
		io::reread(app, id, since).map(|result| result.map(|()| Value::Null))
	})
}

/// Inserts a cell after `after`, or appends it when `after` is absent.
/// `after = 0` inserts before the first cell. The edit is undoable.
pub fn add(
	app: &mut Tern,
	id: u64,
	kind: CellKind,
	source: &str,
	after: Option<u32>,
) -> Result<u32, String> {
	let model = model_mut(app, id)?;
	let at = match after {
		None => model.cells.len(),
		Some(0) => 0,
		Some(key) => {
			model
				.index(key)
				.ok_or_else(|| tr!("blocks.notebook.no_cell_with_that_id").into_owned())?
				+ 1
		},
	};
	let saved = model.blank(kind, source);
	let key = saved.key;
	model.insert(at, vec![saved]);
	app.render();
	Ok(key)
}

/// Replaces a cell's source as an undoable operation, retaining its outputs.
pub fn edit(app: &mut Tern, id: u64, key: u32, source: &str) -> Result<(), String> {
	let model = model_mut(app, id)?;
	let index = model
		.index(key)
		.ok_or_else(|| tr!("blocks.notebook.no_cell_with_that_id").into_owned())?;
	if model.cells[index].run != Run::Idle {
		return Err(tr!("blocks.notebook.cannot_replace_a_queued_or_running_cell").into_owned());
	}
	model.rewrite(index..index + 1, |_, cell| source.clone_into(&mut cell.source));
	app.render();
	Ok(())
}

/// The kernel's current state, interpreter, input request and failure details.
pub fn status(app: &Tern, id: u64) -> Result<Value, String> {
	Ok(view(app, id)?.kernel.state())
}

/// Runs one cell or all cells, completing with their full output snapshots.
/// Kernel startup and execution happen on workers; the window only polls
/// events.
pub fn run(lua: &Lua, app: &mut Tern, id: u64, key: Option<u32>) -> mlua::Result<AnyUserData> {
	let model = model(app, id).map_err(mlua::Error::runtime)?;
	let keys: Vec<u32> = match key {
		Some(key) if model.get(key).is_some() => vec![key],
		Some(_) => {
			return Err(mlua::Error::runtime(
				tr!("blocks.notebook.no_cell_with_that_id").into_owned(),
			));
		},
		None => model.cells.iter().map(|cell| cell.key).collect(),
	};
	let generations: Vec<u64> = keys
		.iter()
		.filter_map(|key| model.get(*key))
		.map(|cell| cell.generation)
		.collect();
	if keys
		.iter()
		.any(|key| model.get(*key).is_some_and(|cell| cell.run != Run::Idle))
	{
		return Err(mlua::Error::runtime(
			tr!("blocks.notebook.cell_is_already_queued_or_running").into_owned(),
		));
	}
	kernel::run(app, id, &keys);
	app.render();
	let epoch = view(app, id).map_err(mlua::Error::runtime)?.kernel.epoch;
	pending::hold(lua, app, "notebook run", None, move |app, _| {
		let view = match view(app, id) {
			Ok(view) => view,
			Err(message) => return Some(Err(message)),
		};
		if let Some(message) = &view.kernel.dead {
			return Some(Err(message.clone()));
		}
		if view.kernel.epoch != epoch {
			return Some(Err(
				tr!("blocks.notebook.kernel_stopped_or_restarted_during_execution").into_owned(),
			));
		}
		let Some(model) = &view.model else {
			return None;
		};
		for (&key, &generation) in keys.iter().zip(&generations) {
			let Some(cell) = model.get(key) else {
				return Some(Err(tr!("blocks.notebook.cell_removed_during_execution").into_owned()));
			};
			if cell.generation != generation {
				return Some(Err(tr!("blocks.notebook.cell_replaced_during_execution").into_owned()));
			}
			if cell.run != Run::Idle {
				return None;
			}
		}
		let cells = keys
			.iter()
			.filter_map(|key| model.get(*key))
			.map(cell)
			.collect();
		Some(Ok(Value::Array(cells)))
	})
}

/// Restarts without a confirmation sheet, completing once the new kernel is
/// idle.
pub fn restart(lua: &Lua, app: &mut Tern, id: u64) -> mlua::Result<AnyUserData> {
	view(app, id).map_err(mlua::Error::runtime)?;
	kernel::restart(app, id, kernel::After::Nothing);
	let epoch = view(app, id).map_err(mlua::Error::runtime)?.kernel.epoch;
	pending::hold(lua, app, "notebook restart", None, move |app, _| {
		let view = match view(app, id) {
			Ok(view) => view,
			Err(message) => return Some(Err(message)),
		};
		if let Some(message) = &view.kernel.dead {
			return Some(Err(message.clone()));
		}
		if view.kernel.epoch != epoch {
			return Some(Err(tr!("blocks.notebook.kernel_stopped_or_restarted_again").into_owned()));
		}
		match view.kernel.chip().0 {
			kernel::Chip::Idle => Some(Ok(view.kernel.state())),
			kernel::Chip::Dead => {
				Some(Err(tr!("blocks.notebook.kernel_died_during_restart").into_owned()))
			},
			_ => None,
		}
	})
}

#[cfg(test)]
mod tests {
	use std::collections::BTreeMap;

	use stencil_notebook::{MimeBundle, Notebook, Stream};

	use super::*;

	#[test]
	fn rich_outputs_preserve_mime_values_metadata_and_tracebacks() {
		let data = MimeBundle(BTreeMap::from([
			(String::from("application/json"), json!({ "value": null, "rows": [1, 2] })),
			(String::from("image/png"), json!("aW1hZ2U=")),
			(String::from("text/plain"), json!("x".repeat(20_000))),
		]));
		let display = output(&Output::DisplayData {
			data:       data.clone(),
			metadata:   serde_json::Map::from_iter([(String::from("width"), json!(480))]),
			display_id: Some(String::from("plot")),
		});
		assert_eq!(display["data"]["application/json"], json!({ "value": null, "rows": [1, 2] }));
		assert_eq!(display["data"]["image/png"], "aW1hZ2U=");
		assert_eq!(display["data"]["text/plain"].as_str().unwrap().len(), 20_000);
		assert_eq!(display["metadata"]["width"], 480);
		assert_eq!(display["display_id"], "plot");
		let result =
			output(&Output::ExecuteResult { count: None, data, metadata: serde_json::Map::new() });
		assert!(result["count"].is_null());
		let error = output(&Output::Error {
			ename:     String::from("ValueError"),
			evalue:    String::from("bad value"),
			traceback: vec![String::from("\u{1b}[31mframe\u{1b}[0m")],
		});
		assert_eq!(error["type"], "error");
		assert_eq!(error["ename"], "ValueError");
		assert_eq!(error["traceback"], json!(["\u{1b}[31mframe\u{1b}[0m"]));
	}

	#[test]
	fn snapshots_keep_stable_keys_order_states_and_complete_streams() {
		let waker = stencil_thread::Wake::Noop;
		let mut model = Model::new(Notebook::new(), &waker);
		let key = model.cells[0].key;
		model.cells[0]
			.outputs
			.push(Output::Stream { name: Stream::Stderr, text: String::from("warning\n") });
		model.cells[0].run = Run::Queued;
		let added = model.blank(CellKind::Raw, "raw text");
		model.insert(0, vec![added]);
		let snapshot = cell(model.get(key).unwrap());
		assert_eq!(snapshot["id"], key);
		assert_eq!(snapshot["state"], "queued");
		assert_eq!(snapshot["outputs"][0]["name"], "stderr");
		assert_eq!(snapshot["outputs"][0]["text"], "warning\n");
		assert!(snapshot["count"].is_null());
		assert_eq!(cell(&model.cells[0])["outputs"], json!([]));
	}

	#[test]
	fn shutdown_invalidates_old_kernel_waits_even_without_a_process() {
		let mut runner = kernel::Runner::default();
		let before = runner.epoch;
		runner.shutdown();
		assert_ne!(runner.epoch, before);
		assert!(!runner.started());
	}
}

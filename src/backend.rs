//! This module contains all leaf methods for [Backend] that are not suitable
//! for inclusion in [`server`][crate::server]
//!
//! This is the final destination in the flowchart.

use std::borrow::Cow;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicUsize};

use dashmap::DashMap;
use derive_more::{Deref, DerefMut};
use fomat_macros::fomat;
use globwalk::FileType;
use serde_json::Value;
use smart_default::SmartDefault;
use tower_lsp_server::Client;
use tower_lsp_server::ls_types::*;
use tree_sitter::{Parser, Tree};

use crate::analyze::{Scope, Type, TypeId, type_cache};
use crate::prelude::*;

use crate::component::{Prop, PropDescriptor};
use crate::config::{CompletionsConfig, Config, DiagnosticsConfig, ModuleConfig, ReferencesConfig, XmlConfig};
use crate::index::{Component, Index, ModuleName, Symbol, SymbolSet};
use crate::model::{Field, FieldKind, Method, ModelEntry, ModelLocation, ModelName, PropertyKind};
use crate::python::top_level_stmt;
use crate::record::Record;
use crate::utils::{MaxVec, Semaphore, strict_canonicalize, to_display_path, uri_to_path};
use crate::{errloc, format_loc, some};

#[derive(Deref)]
pub struct Backend {
	pub client: Client,
	#[deref]
	pub inner: BackendInner,
}

#[derive(SmartDefault)]
pub struct BackendInner {
	/// fs path -> rope, diagnostics etc.
	pub documents: Documents,
	#[default(_code = "DashMap::with_shard_amount(4)")]
	pub record_ranges: DashMap<String, Box<[ByteRange]>>,
	#[default(_code = "DashMap::with_shard_amount(4)")]
	pub ast_map: DashMap<String, Tree>,
	/// Shared so that background indexing can outlive the request that queued it.
	pub index: Arc<Index>,
	pub workspaces: Workspaces,
	#[default(_code = "Semaphore::init_semaphore()")]
	pub root_setup: Semaphore,
	/// Taken while diagnostics are pushed, see [`push_diagnostics`](Backend::push_diagnostics).
	#[default(_code = "tokio::sync::Semaphore::new(1)")]
	pub diagnostics_turn: tokio::sync::Semaphore,
	/// What the client said of its documents that is still being handled.
	pub changes: Arc<crate::utils::Changes>,
	pub capabilities: Capabilities,
	pub project_config: BackendConfig,
}

#[derive(Debug, Default, Clone)]
pub struct Workspace {
	// pub symbols: SymbolsConfig,
	pub completions: CompletionsConfig,
	pub references: ReferencesConfig,
	pub xml: XmlConfig,
}

#[derive(SmartDefault)]
pub struct BackendConfig {
	#[default(200.into())]
	pub symbols_limit: AtomicUsize,
	#[default(200.into())]
	pub completions_limit: AtomicUsize,
	#[default(200.into())]
	pub references_limit: AtomicUsize,
	/// Diagnostics configuration (thread-safe for concurrent access).
	pub diagnostics: std::sync::RwLock<DiagnosticsConfig>,
	/// Whether the built-in RELAX NG schema assistance is enabled globally.
	#[default(true.into())]
	pub xml_schema_completions: AtomicBool,
}

#[derive(Deref, DerefMut, SmartDefault, Debug)]
pub struct Workspaces {
	#[deref]
	#[default(_code = "DashMap::with_shard_amount(4)")]
	inner: DashMap<PathBuf, Workspace>,
}
impl Workspaces {
	#[inline]
	pub fn find_workspace_of<T>(&self, path: &Path, mut func: impl FnMut(&Path, &Workspace) -> Option<T>) -> Option<T> {
		for ws in &self.inner {
			if path.starts_with(ws.key())
				&& let Some(res) = func(ws.key(), &ws)
			{
				return Some(res);
			}
		}
		None
	}
}

#[derive(Debug, Default)]
pub struct Capabilities {
	pub can_notify_changed_config: AtomicBool,
	pub can_notify_changed_watched_files: AtomicBool,
	/// Whether the client is able and expected to explicitly request for diagnostics.
	pub pull_diagnostics: AtomicBool,
	/// Whether [`workspace/workspaceFolders`][request::WorkspaceFoldersRequest] can be called.
	pub workspace_folders: AtomicBool,
	pub can_create_wdp: AtomicBool,
}

pub struct TextDocumentItem {
	pub uri: Uri,
	pub text: Text,
	pub version: i32,
	pub language: Option<Language>,
	pub old_rope: Option<Rope>,
	pub open: bool,
	/// Whether to push diagnostics to a client that does not pull them.
	pub diagnose: bool,
}

pub enum Text {
	Full(String),
	Delta(Vec<TextDocumentContentChangeEvent>),
}

#[derive(Debug)]
pub enum Language {
	Python,
	Xml,
	Javascript,
	Csv,
}

/// Represents a symbol that can be renamed across the workspace.
#[derive(Debug, Clone)]
pub enum RenameableSymbol {
	/// An XML ID (record ID), either qualified (module.id) or unqualified (id).
	XmlId {
		/// The fully qualified ID (module.id format).
		qualified_id: String,
		/// The current module context, used for resolving unqualified IDs.
		current_module: Option<ModuleName>,
	},
	/// A model name (e.g., "sale.order").
	ModelName(ModelName),
	/// A template name (e.g., "web.Layout").
	TemplateName(String),
}

impl RenameableSymbol {
	/// Validates if the new name is valid for this symbol type.
	pub fn validate_new_name(&self, new_name: &str) -> std::result::Result<(), String> {
		if new_name.is_empty() {
			return Err("Name cannot be empty".to_string());
		}

		match self {
			RenameableSymbol::XmlId { .. } => {
				// XML IDs: alphanumeric, underscores, and optionally one dot for qualification
				let parts: Vec<&str> = new_name.split('.').collect();
				if parts.len() > 2 {
					return Err("XML ID can have at most one dot (module.id format)".to_string());
				}
				for part in parts {
					if part.is_empty() {
						return Err("XML ID parts cannot be empty".to_string());
					}
					if !part
						.chars()
						.next()
						.map(|c| c.is_alphabetic() || c == '_')
						.unwrap_or(false)
					{
						return Err("XML ID must start with a letter or underscore".to_string());
					}
					if !part.chars().all(|c| c.is_alphanumeric() || c == '_') {
						return Err("XML ID can only contain alphanumeric characters and underscores".to_string());
					}
				}
				Ok(())
			}
			RenameableSymbol::ModelName(_) => {
				// Model names: lowercase alphanumeric with dots (e.g., sale.order.line)
				let parts: Vec<&str> = new_name.split('.').collect();
				for part in parts {
					if part.is_empty() {
						return Err("Model name parts cannot be empty".to_string());
					}
					if !part.chars().next().map(|c| c.is_alphabetic()).unwrap_or(false) {
						return Err("Model name parts must start with a letter".to_string());
					}
					if !part.chars().all(|c| c.is_alphanumeric() || c == '_') {
						return Err("Model name can only contain alphanumeric characters and underscores".to_string());
					}
				}
				Ok(())
			}
			RenameableSymbol::TemplateName(_) => {
				// Template names: similar to XML IDs but can have multiple dots
				if !new_name
					.chars()
					.next()
					.map(|c| c.is_alphabetic() || c == '_')
					.unwrap_or(false)
				{
					return Err("Template name must start with a letter or underscore".to_string());
				}
				if !new_name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.') {
					return Err(
						"Template name can only contain alphanumeric characters, underscores, and dots".to_string(),
					);
				}
				Ok(())
			}
		}
	}
}

pub struct Document {
	pub rope: Rope,
	/// Might be outdated.
	pub diagnostics_cache: Vec<Diagnostic>,
	/// The current range of unsynced changes.
	pub damage_zone: Option<ByteRange>,
	pub setup: Arc<Semaphore>,
}

impl Document {
	pub fn new(rope: Rope) -> Self {
		Self {
			rope,
			diagnostics_cache: vec![],
			damage_zone: None,
			setup: Default::default(),
		}
	}
}

/// `fs path -> `[`Document`]. A newtype over [`DashMap`] so shard access can offer the
/// contention-tolerant [`await_document`](DocumentMap::await_document) reader.
#[derive(Deref, DerefMut)]
pub struct Documents(DashMap<String, Document>);

impl Default for Documents {
	fn default() -> Self {
		Self(DashMap::with_shard_amount(4))
	}
}

impl Documents {
	/// Shadows [`DashMap::try_get_mut`] for synchronous callers: tolerates short contention from
	/// parallel request handlers, and only reports `Locked` for a lock that stays held.
	/// Async callers should prefer [`get_mut_blocking`](Self::get_mut_blocking).
	pub fn try_get_mut(
		&self,
		key: &str,
	) -> dashmap::try_result::TryResult<dashmap::mapref::one::RefMut<'_, String, Document>> {
		crate::utils::ride_out_contention(|| self.0.try_get_mut(key))
	}

	/// Backstop for [`await_document`](Self::await_document): if a document shard stays locked
	/// this long, treat it as a genuine deadlock rather than transient contention and panic.
	const LOCK_TIMEOUT: core::time::Duration = core::time::Duration::from_secs(5);

	/// Reads a document out of the map, retrying with a short async backoff while its shard is
	/// [`TryResult::Locked`](dashmap::try_result::TryResult::Locked) by another handler.
	///
	/// Since request handlers now run in parallel ([`Spawn`](crate::utils::Spawn)), two handlers
	/// touching the same document race on its shard; a plain `get`/`try_get().expect("deadlock")`
	/// would either wedge a worker thread or panic on that transient contention, dropping the
	/// in-flight edit/request. None of the handlers hold a document guard across an `.await`, so
	/// waiting out the (sub-millisecond) critical section is safe. A genuine deadlock is still
	/// surfaced via the [`LOCK_TIMEOUT`](Self::LOCK_TIMEOUT) panic.
	pub async fn get_blocking(&self, key: &str, ctx: &str) -> Option<dashmap::mapref::one::Ref<'_, String, Document>> {
		use dashmap::try_result::TryResult;
		let fut = async {
			loop {
				match self.0.try_get(key) {
					TryResult::Present(document) => break Some(document),
					TryResult::Absent => break None,
					TryResult::Locked => tokio::time::sleep(core::time::Duration::from_millis(1)).await,
				}
			}
		};
		match tokio::time::timeout(Self::LOCK_TIMEOUT, fut).await {
			Ok(result) => result,
			Err(_) => panic!("{ctx} deadlock"),
		}
	}

	/// Upper bound for [`await_registered`](Self::await_registered).
	const REGISTRATION_TIMEOUT: core::time::Duration = core::time::Duration::from_secs(2);

	/// Waits, for a bounded time, until `did_open` has registered the document `key`.
	///
	/// Gives up silently: the document may legitimately never show up (e.g. an unsupported
	/// language), and callers already handle a missing document.
	pub async fn await_registered(&self, key: &str) {
		let start = std::time::Instant::now();
		while !self.0.contains_key(key) && start.elapsed() < Self::REGISTRATION_TIMEOUT {
			tokio::time::sleep(core::time::Duration::from_millis(2)).await;
		}
	}

	/// Write counterpart of [`get_blocking`](Self::get_blocking).
	///
	/// A writer contends with every handler that is merely *reading* the document, and those can
	/// hold their guard for hundreds of milliseconds (e.g. while populating a large model), so
	/// `try_get_mut().expect("deadlock")` panics on real projects: a dropped `did_change` desyncs
	/// the buffer, a dropped `diagnostic` leaves the editor without diagnostics.
	pub async fn get_mut_blocking(
		&self,
		key: &str,
		ctx: &str,
	) -> Option<dashmap::mapref::one::RefMut<'_, String, Document>> {
		use dashmap::try_result::TryResult;
		let fut = async {
			loop {
				match self.0.try_get_mut(key) {
					TryResult::Present(document) => break Some(document),
					TryResult::Absent => break None,
					TryResult::Locked => tokio::time::sleep(core::time::Duration::from_millis(1)).await,
				}
			}
		};
		match tokio::time::timeout(Self::LOCK_TIMEOUT, fut).await {
			Ok(result) => result,
			Err(_) => panic!("{ctx} deadlock"),
		}
	}
}

/// Data provided by completion providers to be consumed by `completion_resolve`
#[derive(Serialize, Deserialize)]
pub struct CompletionData {
	pub model: String,
}

/// Data stored in CallHierarchyItem.data field for call hierarchy operations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallHierarchyData {
	pub callable: crate::call_graph::CallableId,
}

/// General-purpose methods.
impl Backend {
	/// Maximum number of descendants to show in docstring.
	const INHERITS_LIMIT: usize = 3;

	/// Maximum file line count to process diagnostics each on_change
	pub const DIAGNOSTICS_LINE_LIMIT: usize = 1200;

	#[inline]
	pub fn new(client: Client) -> Self {
		Self {
			client,
			inner: Default::default(),
		}
	}

	pub fn init_workspaces(&self, params: &InitializeParams) {
		let mut workspaces = params
			.workspace_folders
			.as_ref()
			.map(|dirs| {
				dirs.iter()
					.filter_map(|wsdir| {
						let Some(path) = wsdir.uri.to_file_path() else {
							error!("{:?} does not resolve to a proper path, ignoring", wsdir.uri);
							return None;
						};
						Some(path.into_owned())
					})
					.collect::<Vec<_>>()
			})
			.unwrap_or_default();
		if workspaces.is_empty() {
			#[allow(deprecated)]
			if let Some(root) = params
				.root_uri
				.as_ref()
				.and_then(|uri| uri.to_file_path())
				.or_else(|| params.root_path.as_deref().map(Path::new).map(Cow::<Path>::from))
			{
				workspaces.push(root.into_owned());
			}
		}
		if workspaces.is_empty()
			&& let Ok(pwd) = std::env::current_dir()
		{
			workspaces.push(pwd);
		}
		if workspaces.is_empty() {
			warn!("No workspace folders were detected");
		}

		// A client started below the project (an agent that `cd`'d into an addons repo, an editor
		// opened on one module) still means the project: take the nearest directory up with a config.
		// The search stops below the home directory (or `/`), so a stray config there never claims
		// every project.
		let home = std::env::home_dir();
		let mut workspaces = workspaces
			.into_iter()
			.map(|dir| match project_dir(&dir, home.as_deref()) {
				Some(project) if project != dir => {
					info!(
						"using the project config in {} for {}",
						project.display(),
						dir.display()
					);
					project.to_path_buf()
				}
				_ => dir,
			})
			.collect::<Vec<_>>();
		workspaces.dedup();

		'outer: for dir in workspaces {
			for choice in [".odoo_lsp", ".odoo_lsp.json"] {
				let workspace = Path::new(&dir);
				let path = workspace.join(choice);
				let Ok(file) = std::fs::File::open(&path) else { continue };
				match serde_json::from_reader(file) {
					Ok(config) => {
						self.on_change_config(config, Some(workspace));
						continue 'outer;
					}
					Err(err) => error!("could not parse config at {}:\n{err}", path.display()),
				}
				break;
			}
			self.workspaces.insert(dir, Workspace::default());
		}

		if let Some(ref config) = params.initialization_options
			&& let Ok(config) = serde_json::from_value(config.clone())
		{
			self.on_change_config(config, None);
		}
	}

	#[instrument(skip_all, ret)]
	/// Rebuilds the index from what is on disk now, then replays the open documents into it.
	///
	/// This is what makes the server follow the file being worked on (another checkout of the
	/// same modules, see [`Index::prefer_checkout_of`]) and changes made behind its back (a branch
	/// switch, a pull). Modules come back from the persistent cache unless their files changed.
	pub async fn refresh_index(&self) {
		let _blocker = self.root_setup.acquire(loc!()).await;
		self.rebuild_index().await;
	}
	/// [`refresh_index`](Self::refresh_index) for callers that already hold `root_setup`.
	pub(crate) async fn rebuild_index(&self) {
		let started = std::time::Instant::now();
		self.index.clear();
		let workspaces = self.workspaces.iter().map(|ws| ws.key().to_owned()).collect::<Vec<_>>();
		for ws in workspaces {
			if let Err(err) = self.index.add_root(&ws, Some(self.client.clone())).await {
				error!("could not add root {}:\n{err}", ws.display());
			}
		}
		// snapshot first: `on_change` needs the documents for itself
		let open = (self.documents.iter())
			.map(|document| (document.key().clone(), String::from(&document.rope)))
			.collect::<Vec<_>>();
		for (path, text) in open {
			let Some(uri) = Uri::from_file_path(&path) else {
				continue;
			};
			let document = TextDocumentItem {
				uri,
				text: Text::Full(text),
				version: 0,
				language: None,
				old_rope: None,
				// as when it was opened: that is what loads its modules
				open: true,
				// Not diagnosed again: an agent has hundreds of documents open, and this runs
				// whenever it opens a file of another checkout. They are on its next change.
				diagnose: false,
			};
			_ = self.on_change(document).await.inspect_err(|err| warn!("{err}"));
		}
		info!("rebuilt the index in {:?}", started.elapsed());
	}
	pub async fn on_change(&self, params: TextDocumentItem) -> anyhow::Result<()> {
		let split_uri = params.uri.path().as_str().rsplit_once('.');
		let rope;
		let path;
		let root;
		let eager_diagnostics;
		{
			let blocker;
			{
				let mut document = (self.documents)
					.get_mut_blocking(params.uri.path().as_str(), loc!())
					.await
					.expect(format_loc!("(on_change) did not build document"));
				blocker = document.setup.clone();
				match &params.text {
					Text::Full(full) => {
						document.rope = ropey::Rope::from_str(full);
						document.damage_zone = None;
					}
					Text::Delta(_) => {
						// Rope updates are handled by did_change
					}
				}
				rope = document.rope.clone();
				path = uri_to_path(&params.uri)?;
				let root_path = ok!(self.index.find_root_of(&path), "file not under any root");
				root = _P(root_path);
				eager_diagnostics = params.diagnose && self.eager_diagnostics(params.open, &rope);
			}

			let _blocker = if params.open {
				// Hold the blocker while loading modules. `block_wait` acquires atomically,
				// serialising concurrent `on_change`s for the same document instead of
				// panicking in `block` when the per-document lock is already held.
				let b = blocker.acquire(loc!()).await;
				self.index.load_modules_for_document(/*blocker.clone(),*/ &path).await;
				b
			} else {
				blocker.acquire(loc!()).await
			};
		};
		let slice = rope.slice(..);
		match (split_uri, params.language) {
			(Some((_, "py")), _) | (_, Some(Language::Python)) => {
				// the document is not held while parsing, for those that share its shard
				self.on_change_python(&params.text, &params.uri, slice, params.old_rope)?;
				if let Some(mut document) = (self.documents)
					.get_mut_blocking(params.uri.path().as_str(), loc!())
					.await
				{
					document.damage_zone = params.text.damage_zone(slice, document.damage_zone.take());
				}
			}
			(Some((_, "xml")), _) | (_, Some(Language::Xml)) => {
				self.update_xml(root, &params.text, &params.uri, slice, false)?;
			}
			(Some((_, "js")), _) | (_, Some(Language::Javascript)) => {
				self.on_change_js(&params.text, &params.uri, slice, params.old_rope)?;
			}
			other => return Err(errloc!("Unhandled language: {:?}", other)),
		}

		if eager_diagnostics {
			self.push_diagnostics(params.uri, params.version).await;
		}

		Ok(())
	}
	/// Diagnoses the Python document `path` (the key of [`documents`](Self::documents)) in its
	/// damage zone and updates its cached diagnostics, which it returns.
	///
	/// The document is not held while diagnosing: its shard is shared with other documents,
	/// which would block opening and editing them meanwhile.
	pub async fn diagnose_python_document(&self, path: &str, file_path: &Path) -> Option<Vec<Diagnostic>> {
		let (rope, damage_zone, mut diagnostics) = {
			let mut document = self.documents.get_mut_blocking(path, loc!()).await?;
			let cache = core::mem::take(&mut document.diagnostics_cache);
			(document.rope.clone(), document.damage_zone.take(), cache)
		};
		self.diagnose_python(file_path.to_str()?, rope.slice(..), damage_zone, &mut diagnostics);
		if let Some(mut document) = self.documents.get_mut_blocking(path, loc!()).await {
			document.diagnostics_cache.clone_from(&diagnostics);
		}
		Some(diagnostics)
	}
	/// Diagnoses a Python or XML document and publishes the result, for clients that do not
	/// pull diagnostics.
	///
	/// One document at a time: diagnosing blocks a runtime worker, and a burst of them (an
	/// agent opening hundreds of files) would otherwise occupy every worker, leaving requests
	/// queued behind all of it.
	pub async fn push_diagnostics(&self, uri: Uri, version: i32) {
		let Ok(_turn) = self.diagnostics_turn.acquire().await else {
			return;
		};
		let Some(file_path) = uri.to_file_path() else {
			return;
		};
		let path = uri.path().as_str();
		let diagnostics = match path.rsplit_once('.') {
			Some((_, "py")) => {
				let Some(diagnostics) = self.diagnose_python_document(path, &file_path).await else {
					return;
				};
				diagnostics
			}
			Some((_, "xml")) => {
				let Some(rope) = self.documents.get(path).map(|document| document.rope.clone()) else {
					return;
				};
				let mut diagnostics = vec![];
				self.diagnose_xml(&file_path, rope.slice(..), &mut diagnostics);
				if let Some(mut document) = self.documents.get_mut_blocking(path, loc!()).await {
					document.diagnostics_cache.clone_from(&diagnostics);
				}
				diagnostics
			}
			_ => return,
		};
		let client = self.client.clone();
		tokio::spawn(async move { client.publish_diagnostics(uri, diagnostics, Some(version)).await });
	}
	pub async fn did_save_impl(&self, params: DidSaveTextDocumentParams) -> anyhow::Result<()> {
		let uri = params.text_document.uri;
		debug!("{}", uri.path().as_str());
		let (_, extension) = ok!(uri.path().as_str().rsplit_once('.'), "no extension");
		let path = uri_to_path(&uri)?;
		let root = ok!(self.index.find_root_of(&path), "out of root");
		let root = _P(&root);

		match extension {
			"py" => self.did_save_python(uri, root).await?,
			"xml" => self.did_save_xml(uri, root)?,
			_ => {}
		}
		Ok(())
	}
	/// Whether diagnostics should be processed/pushed with each `on_change`.
	pub fn eager_diagnostics(&self, open: bool, rope: &Rope) -> bool {
		!self.capabilities.pull_diagnostics.load(Relaxed)
			&& (open || rope.len_lines(LINE_TYPE) < Self::DIAGNOSTICS_LINE_LIMIT)
	}
	#[instrument(skip_all, fields(uri))]
	pub fn update_ast(
		&self,
		text: &Text,
		uri: &Uri,
		rope: RopeSlice<'_>,
		old_rope: Option<Rope>,
		mut parser: Parser,
	) -> anyhow::Result<()> {
		let file_path = uri_to_path(uri)?;
		let key = file_path
			.to_str()
			.ok_or_else(|| errloc!("non-utf8 path: {:?}", file_path))?;
		let ast = match text {
			Text::Full(full) => parser.parse(full, None),
			Text::Delta(delta) => {
				// a copy: parsing takes long enough for others to need the shard it is in
				let ast = ride_out_contention(|| self.ast_map.try_get(key))
					.expect(format_loc!("deadlock"))
					.map(|ast| ast.clone());
				let mut ast = ok!(ast, "(update_ast) got delta but no ast");
				let old_rope = ok!(old_rope, "delta requires old rope");
				let old_rope = old_rope.slice(..);
				for change in delta {
					// TODO: Handle full text changes in delta
					let range = ok!(change.range, "delta without range");
					let start: ByteOffset = rope_conv(range.start, rope);
					// The old rope is used to calculate the *old* range-end, because
					// the diff may have caused it to fall out of the new rope's bounds.
					let end: ByteOffset = rope_conv(range.end, old_rope);
					let len_new = change.text.len();
					let start_position = tree_sitter::Point {
						row: range.start.line as usize,
						column: range.start.character as usize,
					};
					let old_end_position = tree_sitter::Point {
						row: range.end.line as usize,
						column: range.end.character as usize,
					};
					// calculate new_end_position using rope
					let new_end_offset = ByteOffset(start.0 + len_new);
					let new_end_position: Position = rope_conv(new_end_offset, rope);
					let new_end_position = tree_sitter::Point {
						row: new_end_position.line as usize,
						column: new_end_position.character as usize,
					};
					// let it rip 🚀
					ast.edit(&tree_sitter::InputEdit {
						start_byte: start.0,
						old_end_byte: end.0,
						new_end_byte: start.0 + len_new,
						start_position,
						old_end_position,
						new_end_position,
					});
				}
				let slice = Cow::from(rope.slice(..));
				parser.parse(slice.as_bytes(), Some(&ast))
			}
		};
		let ast = ok!(ast, "No AST was parsed");
		self.ast_map.insert(key.to_string(), ast);
		Ok(())
	}
	pub fn model_references(&self, path: &Path, model: &ModelName) -> anyhow::Result<Option<Vec<Location>>> {
		let record_locations = self
			.index
			.records
			.by_model(model)
			.map(|record| record.location.clone().into());
		let limit = self
			.workspaces
			.find_workspace_of(path, |_, ws| ws.references.limit)
			.unwrap_or_else(|| self.project_config.references_limit.load(Relaxed));
		if let Some(entry) = self.index.models.get(model) {
			let inherit_locations = entry.descendants.iter().map(|loc| loc.0.clone().into());
			Ok(Some(inherit_locations.chain(record_locations).take(limit).collect()))
		} else {
			Ok(Some(record_locations.take(limit).collect()))
		}
	}
	/// Checks if renaming the symbol to the new name would conflict with existing symbols.
	/// Returns an error message if there's a conflict, None otherwise.
	pub fn check_rename_conflicts(&self, symbol: &RenameableSymbol, new_name: &str) -> Option<String> {
		match symbol {
			RenameableSymbol::XmlId { current_module, .. } => {
				// Check if the new XML ID already exists
				let qualified_new = if new_name.contains('.') {
					new_name.to_string()
				} else if let Some(module) = current_module {
					format!("{}.{}", _R(*module), new_name)
				} else {
					new_name.to_string()
				};
				if let Some(existing_id) = _G(&qualified_new)
					&& self.index.records.get(&existing_id).is_some()
				{
					return Some(format!("XML ID '{}' already exists", qualified_new));
				}
				None
			}
			RenameableSymbol::ModelName(_) => {
				// Check if the new model name already exists
				if let Some(new_model) = _G(new_name)
					&& self.index.models.get(&new_model).is_some()
				{
					return Some(format!("Model '{}' already exists", new_name));
				}
				None
			}
			RenameableSymbol::TemplateName(_) => {
				// Check if the new template name already exists
				if let Some(new_template) = _G(new_name)
					&& self.index.templates.get(&new_template).is_some()
				{
					return Some(format!("Template '{}' already exists", new_name));
				}
				None
			}
		}
	}

	/// Builds a WorkspaceEdit for renaming a symbol.
	pub fn build_rename_edit(
		&self,
		symbol: &RenameableSymbol,
		new_name: &str,
		path: &Path,
	) -> anyhow::Result<Option<WorkspaceEdit>> {
		use std::collections::HashMap;

		let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();

		match symbol {
			RenameableSymbol::XmlId {
				qualified_id,
				current_module,
			} => {
				let qualified = some!(crate::python::qualify_xml_id(qualified_id, *current_module));
				let (module, _) = some!(qualified.split_once('.'));
				// the module of an id is where it is defined, a rename cannot change it
				let new_id_part = new_name.rsplit('.').next().unwrap_or(new_name);
				let new_qualified = format!("{module}.{new_id_part}");
				if let Some(definition) = self.xml_id_definition(&qualified) {
					changes.entry(definition.uri).or_default().push(TextEdit {
						range: definition.range,
						new_text: new_id_part.to_string(),
					});
				}
				for use_ in self.xml_id_uses(&qualified) {
					// a use is written either qualified or not, keep it that way
					let written = use_.range.end.character.saturating_sub(use_.range.start.character);
					let new_text = if written as usize == qualified.len() {
						new_qualified.clone()
					} else {
						new_id_part.to_string()
					};
					changes.entry(use_.uri).or_default().push(TextEdit {
						range: use_.range,
						new_text,
					});
				}
			}
			RenameableSymbol::ModelName(model_name) => {
				// Get the model definition location(s)
				if let Some(entry) = self.index.models.get(model_name) {
					// Base definition
					if let Some(base) = &entry.base {
						let loc: Location = base.0.clone().into();
						changes.entry(loc.uri).or_default().push(TextEdit {
							range: loc.range,
							new_text: new_name.to_string(),
						});
					}
					// All _inherit locations
					for desc in &entry.descendants {
						let loc: Location = desc.0.clone().into();
						changes.entry(loc.uri).or_default().push(TextEdit {
							range: loc.range,
							new_text: new_name.to_string(),
						});
					}
				}

				// Get all XML references (model="..." attributes)
				if let Ok(Some(refs)) = self.model_references(path, model_name) {
					for loc in refs {
						changes.entry(loc.uri).or_default().push(TextEdit {
							range: loc.range,
							new_text: new_name.to_string(),
						});
					}
				}
			}
			RenameableSymbol::TemplateName(template_name) => {
				// Get all template references
				if let Ok(Some(refs)) = self.index.template_references(template_name, true) {
					for loc in refs {
						changes.entry(loc.uri).or_default().push(TextEdit {
							range: loc.range,
							new_text: new_name.to_string(),
						});
					}
				}
			}
		}

		if changes.is_empty() {
			Ok(None)
		} else {
			Ok(Some(WorkspaceEdit {
				changes: Some(changes),
				document_changes: None,
				change_annotations: None,
			}))
		}
	}

	/// The main entrypoint for configuration changes.
	///
	/// If `roots` is not given, only `project_config` will be updated.
	pub fn on_change_config(&self, config: Config, root: Option<&Path>) {
		let Config {
			symbols,
			references,
			module,
			completions,
			diagnostics,
			xml,
			index,
		} = config;

		// The index and its cache are shared by all workspaces.
		if let Some(index) = index {
			crate::index::cache::configure(index.cache, index.cache_dir.map(PathBuf::from));
			if let Some(vendored) = index.vendored {
				self.index.vendored.store(vendored, Relaxed);
			}
		}

		let Some(root) = root else {
			warn!("TODO: discarding project config for `module`: {:?}", module);
			if let Some(limit) = completions.and_then(|c| c.limit) {
				self.project_config.completions_limit.store(limit, Relaxed);
			}
			if let Some(enabled) = xml.and_then(|x| x.schema_completions) {
				self.project_config.xml_schema_completions.store(enabled, Relaxed);
			}
			if let Some(limit) = references.and_then(|c| c.limit) {
				self.project_config.references_limit.store(limit, Relaxed);
			}
			if let Some(limit) = symbols.and_then(|c| c.limit) {
				self.project_config.symbols_limit.store(limit, Relaxed);
			}
			if let Some(diag_config) = diagnostics
				&& let Ok(mut guard) = self.project_config.diagnostics.write()
			{
				*guard = diag_config;
			}
			if let Some(ModuleConfig { roots: Some(roots) }) = module.as_ref() {
				for root in roots {
					self.workspaces.insert(PathBuf::from(root), Default::default());
				}
			}
			return;
		};

		let root_config = Workspace {
			// symbols: symbols.unwrap_or_default(),
			references: references.unwrap_or_default(),
			completions: completions.unwrap_or_default(),
			xml: xml.unwrap_or_default(),
		};

		// Update global diagnostics config
		if let Some(diag_config) = diagnostics
			&& let Ok(mut guard) = self.project_config.diagnostics.write()
		{
			*guard = diag_config;
		}

		let Some(ModuleConfig { roots: Some(subroots) }) = module else {
			self.workspaces.insert(root.to_path_buf(), root_config);
			return;
		};

		for subroot in subroots {
			let path = root.join(&subroot);
			let Ok(root) = strict_canonicalize(path) else {
				continue;
			};
			let root_display = root.to_string_lossy();
			if root_display.contains('*') {
				let Ok(glob) = globwalk::glob_builder(root_display)
					.file_type(FileType::DIR | FileType::SYMLINK)
					.build()
				else {
					continue;
				};
				for dir_entry in glob {
					let Ok(root) = dir_entry else { continue };
					self.workspaces.insert(root.path().to_owned(), root_config.clone());
				}
			} else if std::fs::exists(&root).unwrap_or(false) {
				self.workspaces.insert(root.clone(), root_config.clone());
			}
		}
	}
	pub fn ensure_nonoverlapping_roots(&self) {
		let mut redundant = vec![];
		let mut roots = self.workspaces.iter().map(|r| r.key().to_owned()).collect::<Vec<_>>();
		roots.sort_unstable_by_key(|root| root.as_os_str().len());
		info!("{roots:?}");
		for lhs in 1..roots.len() {
			for rhs in 0..lhs {
				if roots[lhs].starts_with(&roots[rhs]) {
					redundant.push(&roots[lhs]);
					break;
				}
			}
		}
		if !redundant.is_empty() {
			warn!(
				concat!(
					"The following configured roots are redundant: {:?}\n",
					"Reconfigure your roots to dismiss this warning.\n",
					"Note that in VSCode, .odoo_lsp configs are applied before workspace folders."
				),
				redundant
			);
		}
		for root in redundant {
			self.workspaces.remove(Path::new(root));
		}
	}

	#[allow(clippy::unused_async)] // reason: custom method
	pub async fn debug_inspect_type(
		&self,
		params: TextDocumentPositionParams,
	) -> tower_lsp_server::jsonrpc::Result<Option<String>> {
		let uri = &params.text_document.uri;
		let rope = {
			let document = some!(self.documents.get(uri.path().as_str()));
			document.rope.clone()
		};
		let file_path = uri.to_file_path().unwrap();
		match file_path.extension().and_then(|ext| ext.to_str()) {
			Some("py") => {
				let ast = some!(self.ast_map.get(file_path.to_str().unwrap()));
				let ByteOffset(offset) = rope_conv(params.position, rope.slice(..));
				let contents = Cow::from(&rope);
				let root = some!(top_level_stmt(ast.root_node(), offset));
				let needle = some!(root.named_descendant_for_byte_range(offset, offset));

				// Get the path symbol for function resolution
				let current_path = self.index.find_root_of(&file_path).map(|root_path| {
					let root_spur = _I(root_path.to_string_lossy());
					PathSymbol::strip_root(root_spur, &file_path)
				});

				let (type_id, _) = some!((self.index).type_of_range(
					root,
					needle.byte_range().map_unit(ByteOffset),
					&contents,
					current_path
				));
				// Use type_display for proper formatting, fall back to debug format
				let display = self
					.index
					.type_display(type_id)
					.unwrap_or_else(|| format!("{type_id:?}").replacen("Text::", "", 1));
				Ok(Some(display))
			}
			Some("xml") => {
				let res = some!(self.xml_debug_inspect_type(params, rope.slice(..)).ok().flatten());
				Ok(Some(res))
			}
			_ => Ok(None),
		}
	}
}

// Helpers that can be scoped to Index and independently testable.
impl Index {
	pub fn complete_model(&self, needle: &str, range: Range, items: &mut MaxVec<CompletionItem>) -> anyhow::Result<()> {
		if !items.has_space() {
			return Ok(());
		}
		let Ok(by_prefix) = self.models.by_prefix.read() else {
			return Ok(());
		};
		let matches = by_prefix
			.iter_prefix(needle.as_bytes())
			.flat_map(|(_, key)| self.models.get(key))
			.map(|model| {
				let label = _R(*model.key()).to_string();
				let module = model.base.as_ref().and_then(|base| {
					let module = self.find_module_of(&base.0.path.to_path())?;
					Some(_R(module).to_string())
				});
				CompletionItem {
					text_edit: Some(CompletionTextEdit::Edit(TextEdit {
						new_text: label.clone(),
						range,
					})),
					label,
					detail: module,
					kind: Some(CompletionItemKind::CLASS),
					..Default::default()
				}
			});
		items.extend(matches);
		Ok(())
	}
	/// If `view_model` is set and `model_filter` is exactly `["ir.ui.view"]`,
	/// only views targeting the provided view model will be completed.
	pub fn complete_xml_id(
		&self,
		needle: &str,
		range: ByteRange,
		rope: RopeSlice<'_>,
		model_filter: Option<&[ImStr]>,
		current_module: ModuleName,
		view_model: Option<ModelName>,
		items: &mut MaxVec<CompletionItem>,
	) -> anyhow::Result<()> {
		if !items.has_space() {
			return Ok(());
		}
		let range = rope_conv(range, rope);
		let Ok(by_prefix) = self.records.by_prefix.try_read() else {
			return Ok(());
		};
		let filters_is_view_filter = matches!(model_filter, Some([ir_ui_view]) if ir_ui_view.as_str() == "ir.ui.view");
		let model_filters: Option<Vec<ModelName>> = model_filter.map(|models| {
			models
				.iter()
				.filter_map(|model| _G(model).map(ModelName::from))
				.collect()
		});
		fn completion_item(record: &Record, current_module: ModuleName, range: Range, scoped: bool) -> CompletionItem {
			let label = if record.module == current_module && !scoped {
				record.id.to_string()
			} else {
				record.qualified_id()
			};
			let model = record.model.as_ref().map(|model| _R(*model).to_string());
			CompletionItem {
				text_edit: Some(CompletionTextEdit::InsertAndReplace(InsertReplaceEdit {
					new_text: label.clone(),
					insert: range,
					replace: range,
				})),
				label,
				detail: model,
				kind: Some(CompletionItemKind::REFERENCE),
				..Default::default()
			}
		}
		if let Some((module, needle)) = needle.split_once('.') {
			let Some(module) = _G(module).map(Into::into) else {
				return Ok(());
			};
			let completions = by_prefix.iter_prefix(needle.as_bytes()).flat_map(|(_, keys)| {
				keys.iter().flat_map(|key| {
					if let Some(record) = self.records.get(key)
						&& record.module == module
						&& model_filters
							.as_ref()
							.is_none_or(|filters| record.model.as_ref().map(|m| filters.contains(m)).unwrap_or(false))
						&& (!filters_is_view_filter
							|| view_model
								.is_none_or(|view_model| self.records.is_target_view_model_of(&view_model, key)))
					{
						Some(completion_item(&record, current_module, range, true))
					} else {
						None
					}
				})
			});
			items.extend(completions);
		} else {
			let completions = by_prefix.iter_prefix(needle.as_bytes()).flat_map(|(_, keys)| {
				keys.iter().flat_map(|key| {
					if let Some(record) = self.records.get(key)
						&& model_filters
							.as_ref()
							.is_none_or(|filters| record.model.as_ref().map(|m| filters.contains(m)).unwrap_or(false))
						&& (!filters_is_view_filter
							|| view_model
								.is_none_or(|view_model| self.records.is_target_view_model_of(&view_model, key)))
					{
						Some(completion_item(&record, current_module, range, false))
					} else {
						None
					}
				})
			});
			items.extend(completions);
		}
		Ok(())
	}
	/// `for_only_prop` should be specified if a particular kind of [property][PropertyKind] should be included,
	/// defaults to any if not specified.
	///
	/// If set, `field_model_filter` will remove relational (and non-Many2one) fields that do not match the specified model.
	pub fn complete_property_name(
		&self,
		needle: &str,
		range: ByteRange,
		model: ImStr,
		rope: RopeSlice<'_>,
		for_only_prop: Option<PropertyKind>,
		field_model_filter: Option<&str>,
		in_string: bool,
		public_only: bool,
		items: &mut MaxVec<CompletionItem>,
	) -> anyhow::Result<()> {
		if !items.has_space() {
			return Ok(());
		}
		let model_key = _I(&model);
		let range = rope_conv(range.clone(), rope);
		let Some(model_entry) = self.models.populate_properties(model_key.into(), &[]) else {
			return Ok(());
		};
		trace!(needle, ?range, model = %model, ?for_only_prop);
		let iter = if needle.is_empty() {
			model_entry.properties_by_prefix.iter()
		} else {
			model_entry.properties_by_prefix.iter_prefix(needle.as_bytes())
		};
		let completions = iter.filter_map(|(property_name, kind)| {
			if for_only_prop.as_ref().is_some_and(|target| target != kind) {
				return None;
			}
			if public_only && property_name.starts_with(b"_") {
				return None;
			}
			// SAFETY: only utf-8 bytestrings from interner() are allowed
			let label = unsafe { core::str::from_utf8_unchecked(property_name).to_string() };
			let mut new_text = label.to_string();
			let mut insert_text_format = None;
			if !in_string && matches!(kind, PropertyKind::Method) {
				let takes_no_arguments = _G(&label)
					.zip(model_entry.methods.as_ref())
					.and_then(|(key, methods)| methods.get(&Symbol::<Method>::from(key)))
					.is_some_and(|method| matches!(method.arguments.as_deref(), Some([])));
				new_text += if takes_no_arguments { "()$0" } else { "(${1:})$0" };
				insert_text_format = Some(InsertTextFormat::SNIPPET);
			}
			let lsp_kind;
			let mut label_details = None;
			match kind {
				PropertyKind::Field => {
					lsp_kind = CompletionItemKind::FIELD;
					if let Some(field_key) = _G(&label)
						&& let Some(ref fields) = model_entry.fields
						&& let Some(field) = fields.get(&field_key)
					{
						let mut description = None;
						if let FieldKind::Relational(rel) = field.kind {
							if field_model_filter
								.is_some_and(|filter| _R(field.type_) != "Many2one" || _R(rel) != filter)
							{
								return None;
							}
							description = Some(_R(rel).to_string());
						} else if field_model_filter.is_some() {
							return None;
						}
						let field_type = _R(field.type_);
						label_details = Some(CompletionItemLabelDetails {
							detail: Some(format!(" {field_type}")),
							description,
						});
					}
				}
				PropertyKind::Method => {
					lsp_kind = CompletionItemKind::METHOD;
				}
			}
			Some(CompletionItem {
				label,
				label_details,
				kind: Some(lsp_kind),
				insert_text_format,
				text_edit: Some(CompletionTextEdit::Edit(TextEdit { range, new_text })),
				data: serde_json::to_value(CompletionData {
					model: model.to_string(),
				})
				.ok(),
				..Default::default()
			})
		});
		items.extend(completions);
		Ok(())
	}
	pub fn complete_component_prop(
		&self,
		range: ByteRange,
		rope: RopeSlice<'_>,
		component: &str,
		items: &mut MaxVec<CompletionItem>,
	) -> anyhow::Result<()> {
		let component = ok!(_G(component), "(complete_component_prop) component");
		let component = ok!(self.components.get(&component), "component");
		let range = rope_conv(range, rope);
		let completions = component.props.iter().map(|(prop, desc)| {
			let prop = _R(prop);
			CompletionItem {
				text_edit: Some(CompletionTextEdit::InsertAndReplace(InsertReplaceEdit {
					new_text: prop.to_string(),
					insert: range,
					replace: range,
				})),
				label: prop.to_string(),
				kind: Some(CompletionItemKind::PROPERTY),
				detail: Some(format!("{:?}", desc.type_)),
				..Default::default()
			}
		});
		items.extend(completions);
		Ok(())
	}
	/// Complete attributes of odoo.api.Environment (e.g., user, company, ref)
	pub fn complete_env_attributes(
		&self,
		needle: &str,
		range: ByteRange,
		rope: RopeSlice<'_>,
		items: &mut MaxVec<CompletionItem>,
	) -> anyhow::Result<()> {
		use crate::analyze::{ENV_ATTRIBUTES, EnvAttrKind};

		if !items.has_space() {
			return Ok(());
		}
		let range = rope_conv(range, rope);
		let completions = ENV_ATTRIBUTES.iter().filter_map(|attr| {
			if !needle.is_empty() && !attr.name.starts_with(needle) {
				return None;
			}
			let kind = match attr.kind {
				EnvAttrKind::Model => CompletionItemKind::FIELD,
				EnvAttrKind::Method => CompletionItemKind::METHOD,
				EnvAttrKind::Property => CompletionItemKind::PROPERTY,
			};
			let mut new_text = attr.name.to_string();
			let mut insert_text_format = None;
			if attr.kind == EnvAttrKind::Method {
				new_text.push_str("(${1:})$0");
				insert_text_format = Some(InsertTextFormat::SNIPPET);
			}
			Some(CompletionItem {
				label: attr.name.to_string(),
				kind: Some(kind),
				label_details: Some(CompletionItemLabelDetails {
					detail: Some(format!(" {}", attr.type_display)),
					description: None,
				}),
				insert_text_format,
				text_edit: Some(CompletionTextEdit::Edit(TextEdit { range, new_text })),
				..Default::default()
			})
		});
		items.extend(completions);
		Ok(())
	}
	/// Hover information for an Environment attribute
	pub fn hover_env_attribute(&self, attr_name: &str, range: Option<Range>) -> anyhow::Result<Option<Hover>> {
		use crate::analyze::ENV_ATTRIBUTES;

		let attr = ENV_ATTRIBUTES.iter().find(|a| a.name == attr_name);
		let Some(attr) = attr else {
			return Ok(None);
		};

		let value = fomat! {
			"```py\n"
			"(env) " (attr.name) ": " (attr.type_display)
			"\n```"
		};
		Ok(Some(Hover {
			range,
			contents: HoverContents::Markup(MarkupContent {
				kind: MarkupKind::Markdown,
				value,
			}),
		}))
	}
	/// Jump to definition for an Environment attribute (jumps to the model if applicable)
	pub fn jump_def_env_attribute(&self, attr_name: &str) -> anyhow::Result<Option<Location>> {
		use crate::analyze::ENV_ATTRIBUTES;

		let attr = ENV_ATTRIBUTES.iter().find(|a| a.name == attr_name);
		let Some(attr) = attr else {
			return Ok(None);
		};

		// If this attribute returns a model, jump to the model definition
		if let Some(model_name) = attr.model {
			return self.jump_def_model(model_name);
		}

		Ok(None)
	}
	pub fn complete_template_name(
		&self,
		needle: &str,
		range: Range,
		items: &mut MaxVec<CompletionItem>,
	) -> anyhow::Result<()> {
		if !items.has_space() {
			return Ok(());
		}
		let Ok(by_prefix) = self.templates.by_prefix.read() else {
			return Ok(());
		};
		let matches = by_prefix.iter_prefix(needle.as_bytes()).map(|(_, key)| {
			let label = _R(*key).to_string();
			CompletionItem {
				text_edit: Some(CompletionTextEdit::InsertAndReplace(InsertReplaceEdit {
					new_text: label.clone(),
					insert: range,
					replace: range,
				})),
				label,
				kind: Some(CompletionItemKind::REFERENCE),
				..Default::default()
			}
		});
		items.extend(matches);
		Ok(())
	}
	pub fn completion_resolve_method(&self, completion: &mut CompletionItem) -> Option<()> {
		let CompletionData { model } = completion
			.data
			.take()
			.and_then(|raw| serde_json::from_value(raw).ok())?;
		let method = _G(&completion.label)?;
		let model_key = _G(&model)?;
		let method_name = _R(method);
		let rtype = self.eval_method_rtype(method.into(), model_key, None);
		let rtype = rtype.and_then(|rtype| self.type_display(rtype));
		let entry = self.models.get(&model_key)?;
		let methods = entry.methods.as_ref()?;
		let method_entry = methods.get(&method)?;

		completion.documentation = Some(Documentation::MarkupContent(MarkupContent {
			kind: MarkupKind::Markdown,
			value: self.method_docstring(method_name, method_entry, rtype.as_deref()),
		}));

		Some(())
	}
	pub fn method_docstring(&self, name: &str, method: &Method, rtype: Option<&str>) -> String {
		let origin_fragment = match method.locations.as_slice() {
			[] => String::new(),
			[first, rest @ ..] => {
				let rest = rest.iter().filter_map(|override_| {
					self.find_module_of(&override_.path.to_path())
						.map(|module| (_R(module), override_, override_.range))
				});
				fomat! {
					if let Some(module) = self.find_module_of(&first.path.to_path())
					{
						"*Defined in:* `" (_R(module)) "`  \n"
					}
					if let Some(help) = &method.docstring {
						match help.to_string() {
							empty if empty.is_empty() => {}
							other => {
								(other) "\n\n"
							}
						}
					}
					for (idx, (module, override_, range)) in rest.enumerate() {
						if idx == 0 { "*Overridden in:*\n" }
						"- [`" (module) "`](" (to_display_path(override_.path.to_path())) "#L" (range.start.line + 1) ") in " (override_.path.subpath()) ":" (range.start.line + 1)
					} sep { "\n" }
				}
			}
		};
		let rtype = rtype.unwrap_or("...");
		let params_fragment = match method.arguments.as_deref() {
			None => "...".to_string(),
			Some([]) => String::new(),
			Some([single]) => format!("{single}"),
			Some([one, two]) => format!("{one}, {two}"),
			Some(params) => fomat! {
				"\n    "
				for param in params { (param) } sep { ",\n    " }
				"\n"
			},
		};
		fomat! {
			"```python\n"
			"(method) def " (name) "(" (params_fragment) ") -> " (rtype)
			"\n```\n"
			(origin_fragment)
		}
	}
	#[instrument(level = "trace", skip_all, fields(name, type_))]
	pub fn hover_variable(
		&self,
		name: Option<&str>,
		type_: TypeId,
		range: Option<Range>,
	) -> anyhow::Result<Option<Hover>> {
		let type_fragment = match type_cache().resolve(type_) {
			Type::Method(model, method) => return self.hover_property_name(method, _R(model), range),
			_ => self.type_display(type_),
		};
		let type_fragment = type_fragment.as_deref().unwrap_or("Unknown");
		let value = fomat! {
			"```py\n"
			if let Some(name) = name { "(variable) " (name) ": " } (type_fragment)
			"\n```"
		};
		Ok(Some(Hover {
			range,
			contents: HoverContents::Markup(MarkupContent {
				kind: MarkupKind::Markdown,
				value,
			}),
		}))
	}
	pub fn completion_resolve_field(&self, completion: &mut CompletionItem) -> Option<()> {
		let CompletionData { model } = completion
			.data
			.take()
			.and_then(|raw| serde_json::from_value(raw).ok())?;
		let field = _G(&completion.label)?;
		let model = _G(model)?;
		let mut entry = self.models.try_get_mut(&model).expect(format_loc!("deadlock"))?;
		let fields = entry.fields.as_mut()?;
		let field_entry = fields.get(&field).cloned()?;
		drop(entry);

		let type_ = _R(field_entry.type_);
		let mut relation = completion
			.label_details
			.as_ref()
			.and_then(|label_details| label_details.description.as_deref());
		if relation.is_none()
			&& let Some(rel) = self.models.resolve_related_field(field.into(), model)
		{
			relation = Some(_R(rel))
		}
		completion.detail = match relation {
			None => Some(format!("{type_}(…)")),
			Some(relation) => Some(format!("{type_}(\"{relation}\", …)")),
		};
		completion.documentation = Some(Documentation::MarkupContent(MarkupContent {
			kind: MarkupKind::Markdown,
			value: self.field_docstring(&field_entry, false),
		}));

		Some(())
	}
	pub fn field_docstring(&self, field: &Field, signature: bool) -> String {
		fomat! {
			if signature {
				"```python\n"
				"(field) " (_R(field.type_)) r#"("#
				match &field.kind {
					FieldKind::Value | FieldKind::Related(_) => {}
					FieldKind::Relational(relation) => { "\"" (_R(*relation)) "\", " }
				}
				"…)\n```  \n"
			}
			if let Some(module) = self.find_module_of(&field.location.path.to_path())
			{
				"*Defined in:* `" (_R(module)) "`  \n"
			}
			if let Some(help) = &field.help { (help.to_string()) }
		}
	}
	#[instrument(level = "trace", skip_all, fields(name, model))]
	pub fn hover_property_name(&self, name: &str, model: &str, range: Option<Range>) -> anyhow::Result<Option<Hover>> {
		let model_key = _I(model);
		let entry = some!(self.models.populate_properties(model_key.into(), &[]));
		let prop = _G(name);
		if let Some(prop) = prop
			&& let Some(ref fields) = entry.fields
			&& let Some(field) = fields.get(&prop)
		{
			Ok(Some(Hover {
				range,
				contents: HoverContents::Markup(MarkupContent {
					kind: MarkupKind::Markdown,
					value: self.field_docstring(field, true),
				}),
			}))
		} else if let Some(prop) = prop
			&& let Some(ref methods) = entry.methods
			&& methods.contains_key(&prop)
		{
			drop(entry);
			let rtype = self.eval_method_rtype(prop.into(), model_key, None);
			let rtype = rtype.and_then(|rtype| self.type_display(rtype));
			let model = self.models.get(&model_key).unwrap();
			let method = model.methods.as_ref().unwrap().get(&prop).unwrap();
			Ok(Some(Hover {
				range,
				contents: HoverContents::Markup(MarkupContent {
					kind: MarkupKind::Markdown,
					value: self.method_docstring(name, method, rtype.as_deref()),
				}),
			}))
		} else {
			drop(entry);
			let attr_type = some!(self.type_of_attribute(&Type::Model(ImStr::from(model)), name, &Scope::new(None)));
			self.hover_variable(Some(name), type_cache().get_or_intern(attr_type), range)
		}
	}
	/// Returns a Markdown-formatted docstring for a model.
	pub fn model_docstring(&self, model: &ModelEntry, model_name: Option<&str>, identifier: Option<&str>) -> String {
		let module = model
			.base
			.as_ref()
			.and_then(|base| self.find_module_of(&base.0.path.to_path()));
		let mut descendants = model
			.descendants
			.iter()
			.map(|loc| &loc.0)
			.scan(SymbolSet::default(), |mods, loc| {
				let Some(module) = self.find_module_of(&loc.path.to_path()) else {
					return Some(None);
				};
				if mods.insert(module) {
					Some(Some(module))
				} else {
					Some(None)
				}
			})
			.flatten();
		fomat! {
			if let Some(name) = model_name {
				"```python\n"
				if let Some(ident) = identifier { "(variable) " (ident) ": " } "Model[\"" (name) "\"]\n"
				"```  \n"
			}
			if let Some(module) = module {
				"*Defined in:* `" (_R(module)) "`  \n"
			}
			for (idx, descendant) in descendants
				.by_ref()
				.take(Backend::INHERITS_LIMIT)
				.enumerate()
			{
				if idx == 0 { "*Inherited in:* " } "`" (_R(descendant)) "`"
			} sep { ", " }
			match descendants.count() {
				0 => {}
				remaining => { " (+" (remaining) " modules)" }
			}
			if let Some(help) = &model.docstring {
				match help.to_string() {
					empty if empty.is_empty() => {}
					other => {
						"  \n" (other)
					}
				}
			}
		}
	}
	pub fn template_references(&self, name: &str, include_definition: bool) -> anyhow::Result<Option<Vec<Location>>> {
		let name = some!(_G(name));
		let template = some!(self.templates.get(&name));
		let definition_location = if include_definition {
			template.value().location.clone().map(Location::from)
		} else {
			None
		};
		let descendant_locations = (template.value().descendants)
			.iter()
			.flat_map(|tpl| tpl.location.clone().map(Location::from));
		let mut locations = definition_location
			.into_iter()
			.chain(descendant_locations)
			.collect::<Vec<_>>();

		if let Some(component) = self.components.by_template.get(&name)
			&& let Some(component) = self.components.get(component.value())
			&& let Some(ref location) = component.location
		{
			locations.push(location.clone().into());
			let last = locations.swap_remove(0);
			locations.push(last);
		}
		Ok(Some(locations))
	}
	pub fn method_references(&self, prop: &str, model: &str) -> anyhow::Result<Option<Vec<Location>>> {
		let model_key = _I(model);
		let entry = some!(self.models.populate_properties(model_key.into(), &[]));
		let prop = some!(_G(prop));
		let method = some!(some!(entry.methods.as_ref()).get(&prop));
		Ok(Some(
			method.locations.iter().map(|loc| loc.deref().clone().into()).collect(),
		))
	}

	/// Build a CallHierarchyItem for a callable (method or function).
	pub fn build_call_hierarchy_item(&self, callable: &crate::call_graph::CallableId) -> Option<CallHierarchyItem> {
		use crate::call_graph::CallableId;

		match callable {
			CallableId::Method { model, method } => {
				// Look up the method in the model index
				let model_key = _G(model)?;
				let entry = self.models.populate_properties(model_key.into(), &[])?;
				let method_key = _G(method)?;
				let method_info = entry.methods.as_ref()?.get(&method_key)?;

				// Get the first active location
				let location = method_info.locations.iter().find(|loc| loc.active)?;

				let uri: Uri = format!("file://{}", location.path).parse().ok()?;

				Some(CallHierarchyItem {
					name: method.clone(),
					kind: SymbolKind::METHOD,
					tags: None,
					detail: Some(model.clone()),
					uri,
					range: location.range,
					selection_range: location.range,
					data: serde_json::to_value(CallHierarchyData {
						callable: callable.clone(),
					})
					.ok(),
				})
			}
			CallableId::Function { path, name } => {
				// Look up the function in the function index by path string and name
				let func_key = _G(name)?;
				let file_path = std::path::Path::new(path);
				let (_, func_info) = self.functions.find_in_file(file_path, &func_key.into())?;

				// Check if the function location is active
				if !func_info.location.active {
					return None;
				}

				let uri: Uri = format!("file://{}", func_info.location.path).parse().ok()?;

				Some(CallHierarchyItem {
					name: name.clone(),
					kind: SymbolKind::FUNCTION,
					tags: None,
					detail: Some(path.clone()),
					uri,
					range: func_info.location.range,
					selection_range: func_info.location.range,
					data: serde_json::to_value(CallHierarchyData {
						callable: callable.clone(),
					})
					.ok(),
				})
			}
		}
	}

	pub fn hover_record(&self, xml_id: &str, range: Option<Range>) -> anyhow::Result<Option<Hover>> {
		let key = some!(_G(xml_id));
		let record = some!(self.records.get(&key));
		let model = match record.model.as_ref() {
			Some(model) => _R(*model),
			None => "<unknown>",
		};
		let value = format!("<record id=\"{xml_id}\" model=\"{model}\"/>");
		Ok(Some(Hover {
			contents: HoverContents::Scalar(MarkedString::LanguageString(LanguageString {
				language: "xml".to_owned(),
				value,
			})),
			range,
		}))
	}
	fn find_prop_recursive(&self, component: &Symbol<Component>, prop: &Symbol<Prop>) -> Option<PropDescriptor> {
		let component = self.components.get(component)?;
		if let Some(prop) = component.props.get(prop) {
			return Some(prop.clone());
		}
		for ancestor in &component.ancestors {
			if let Some(prop) = self.find_prop_recursive(ancestor, prop) {
				return Some(prop);
			}
		}
		None
	}
	pub fn jump_def_component_prop(&self, component: &str, prop: &str) -> anyhow::Result<Option<Location>> {
		let component = some!(_G(component));
		let prop = some!(_G(prop));
		let prop = some!(self.find_prop_recursive(&component.into(), &prop.into()));
		Ok(Some(prop.location.into()))
	}
	pub fn jump_def_template_name(&self, name: &str) -> anyhow::Result<Option<Location>> {
		let name = some!(_G(name));
		let entry = some!(self.templates.get(&name));
		let location = some!(&entry.value().location);
		Ok(Some(location.clone().into()))
	}
	pub fn jump_def_widget(&self, widget: &str) -> anyhow::Result<Option<Location>> {
		let field = some!(self.widgets.get(widget.as_bytes()));
		Ok(Some(field.value().clone().into()))
	}
	pub fn hover_template(&self, name: &str, range: Option<Range>) -> Option<Hover> {
		let key = _G(name)?;
		let template = self.templates.get(&key)?;
		let module = template
			.location
			.as_ref()
			.and_then(|loc| self.find_module_of(&loc.path.to_path()));
		let value = fomat!(
			"```xml\n"
			"<t t-name=\"" (name) "\"/>\n"
			"```"
			if let Some(module) = module {
				"\n*Defined in:* `" (_R(module)) "`"
			}
		);
		Some(Hover {
			contents: HoverContents::Scalar(MarkedString::String(value)),
			range,
		})
	}
	#[instrument(skip_all, fields(property, model))]
	pub fn jump_def_property_name(&self, property: &str, model: &str) -> anyhow::Result<Option<Location>> {
		let model_key = _I(model);
		let entry = some!(self.models.populate_properties(model_key.into(), &[]));
		let prop = some!(_G(property));
		if let Some(ref fields) = entry.fields
			&& let Some(field) = fields.get(&prop)
		{
			Ok(Some(field.location.deref().clone().into()))
		} else if let Some(ref methods) = entry.methods
			&& let Some(method) = methods.get(&prop)
		{
			Ok(Some(some!(method.locations.first()).deref().clone().into()))
		} else {
			warn!(
				has_fields = entry.fields.is_some(),
				has_methods = entry.methods.is_some(),
				"{model}::{property} was not in either fields nor methods;"
			);
			Ok(None)
		}
	}
	pub fn jump_def_action_tag(&self, tag: &str) -> anyhow::Result<Option<Location>> {
		let field = some!(self.actions.get(tag.as_bytes()));
		Ok(Some(field.value().clone().into()))
	}
	pub fn jump_def_config_parameter(&self, key: &str) -> anyhow::Result<Option<Location>> {
		let locations = some!(self.config_parameters.get(key.as_bytes()));
		Ok(locations.value().first().map(|loc| loc.clone().into()))
	}
	pub fn config_parameter_references(&self, key: &str) -> anyhow::Result<Option<Vec<Location>>> {
		let locations = some!(self.config_parameters.get(key.as_bytes()));
		Ok(Some(locations.value().iter().map(|loc| loc.clone().into()).collect()))
	}
	pub fn hover_config_parameter(&self, key: &str, range: Option<Range>) -> anyhow::Result<Option<Hover>> {
		let locations = some!(self.config_parameters.get(key.as_bytes()));
		let module = (locations.value().first()).and_then(|loc| self.find_module_of(&loc.path.to_path()));
		let value = fomat!(
			"```\n"
			"(ir.config_parameter) " (key) "\n"
			"```"
			if let Some(module) = module {
				"\n*Defined in:* `" (_R(module)) "`"
			}
		);
		Ok(Some(Hover {
			contents: HoverContents::Scalar(MarkedString::String(value)),
			range,
		}))
	}
	#[instrument(level = "trace", skip(self), ret)]
	pub fn hover_model(
		&self,
		model_str_key: &str,
		range: Option<Range>,
		definition: bool,
		identifier: Option<&str>,
	) -> anyhow::Result<Option<Hover>> {
		let model_key = some!(_G(model_str_key));
		let model = some!(self.models.get(&model_key));
		Ok(Some(Hover {
			range,
			contents: HoverContents::Markup(MarkupContent {
				kind: MarkupKind::Markdown,
				value: self.model_docstring(&model, definition.then_some(model_str_key), identifier),
			}),
		}))
	}
	pub fn jump_def_model(&self, model: &str) -> anyhow::Result<Option<Location>> {
		let model = some!(_G(model));
		if let Some(model) = self.models.get(&model)
			&& let Some(ModelLocation(ref base, _)) = model.base
		{
			return Ok(Some(base.clone().into()));
		}

		Ok(None)
	}
	/// - `uri`: the currently editing file's URL, used to determine the correct module if `cursor_value` is unscoped (i.e. contains no `.`)
	pub fn jump_def_xml_id(&self, cursor_value: &str, uri: &Uri) -> anyhow::Result<Option<Location>> {
		let mut value = Cow::from(cursor_value);
		let path = some!(uri.to_file_path());
		if !value.contains('.') {
			'unscoped: {
				if let Some(module) = self.find_module_of(&path) {
					value = format!("{}.{value}", _R(module)).into();
					break 'unscoped;
				}
				debug!(
					"Could not find a reference for {} in {}: could not infer module",
					cursor_value,
					uri.path().as_str()
				);
				return Ok(None);
			}
		}
		let record_id = some!(_G(value));
		Ok((self.records.get(&record_id)).map(|record| record.location.clone().into()))
	}
	pub fn complete_action_tag(
		&self,
		range: ByteRange,
		rope: RopeSlice<'_>,
		items: &mut MaxVec<CompletionItem>,
	) -> anyhow::Result<()> {
		let range = rope_conv(range, rope);
		let completions = self.actions.iter().flat_map(|tag| {
			let tag = tag.key().to_string();
			Some(CompletionItem {
				text_edit: Some(CompletionTextEdit::Edit(TextEdit {
					range,
					new_text: tag.clone(),
				})),
				label: tag,
				kind: Some(CompletionItemKind::ENUM),
				..Default::default()
			})
		});
		items.extend(completions);
		Ok(())
	}
	pub fn complete_config_parameter(
		&self,
		needle: &str,
		range: ByteRange,
		rope: RopeSlice<'_>,
		items: &mut MaxVec<CompletionItem>,
	) -> anyhow::Result<()> {
		let range = rope_conv(range, rope);
		let mut keys = (self.config_parameters.iter())
			.filter(|entry| entry.key().starts_with(needle))
			.map(|entry| entry.key().to_string())
			.collect::<Vec<_>>();
		keys.sort();
		items.extend(keys.into_iter().map(|key| CompletionItem {
			text_edit: Some(CompletionTextEdit::Edit(TextEdit {
				range,
				new_text: key.clone(),
			})),
			label: key,
			kind: Some(CompletionItemKind::CONSTANT),
			..Default::default()
		}));
		Ok(())
	}
	pub fn hover_component(&self, name: &str, range: Option<Range>) -> Option<Hover> {
		let key = _G(name)?;
		let component = self.components.get(&key)?;
		let module = component
			.location
			.as_ref()
			.and_then(|loc| self.find_module_of(&loc.path.to_path()));
		let value = fomat!(
			"```js\n"
			"(component) class " (name) "\n"
			"```"
			if let Some(module) = module {
				"\n*Defined in:* `" (_R(module)) "`"
			}
		);
		Some(Hover {
			contents: HoverContents::Scalar(MarkedString::String(value)),
			range,
		})
	}
	pub fn complete_widget(
		&self,
		range: ByteRange,
		rope: RopeSlice<'_>,
		items: &mut MaxVec<CompletionItem>,
	) -> anyhow::Result<()> {
		let range = rope_conv(range, rope);
		let completions = self.widgets.iter().flat_map(|widget| {
			let widget = widget.key().to_string();
			Some(CompletionItem {
				text_edit: Some(CompletionTextEdit::Edit(TextEdit {
					range,
					new_text: widget.clone(),
				})),
				label: widget,
				kind: Some(CompletionItemKind::ENUM),
				..Default::default()
			})
		});
		items.extend(completions);
		Ok(())
	}
	pub fn code_action_for_model(&self, model: &str, path: &Path) -> anyhow::Result<Option<CodeActionResponse>> {
		some!(_G(model));
		let mut out = vec![CodeActionOrCommand::Command(Command {
			title: "Jump to view definitions".to_string(),
			command: "jump_view".to_string(),
			arguments: Some(vec![Value::String(model.to_string())]),
		})];
		if let Some(module) = self.find_module_of(path) {
			out.push(CodeActionOrCommand::Command(Command {
				title: "Jump to view definition in this module".to_string(),
				command: "jump_view".to_string(),
				arguments: Some(vec![
					Value::String(model.to_string()),
					Value::String(_R(module).to_string()),
				]),
			}));
		}
		Ok(Some(out))
	}
}

impl Text {
	/// Returns None if not a delta, the resulting range is empty, or if conversion of any range fails.
	fn damage_zone(&self, rope: RopeSlice<'_>, seed: Option<ByteRange>) -> Option<ByteRange> {
		let deltas = match self {
			Self::Full(_) => return None,
			Self::Delta(deltas) => deltas,
		};
		#[allow(clippy::reversed_empty_ranges)]
		const NULL_RANGE: core::ops::Range<usize> = usize::MAX..usize::MIN;
		let mut out = seed.clone().unwrap_or_else(|| NULL_RANGE.map_unit(ByteOffset)).erase();
		for delta in deltas {
			let Some(range) = delta.range else {
				out = NULL_RANGE;
				continue;
			};
			let range: ByteRange = rope_conv(range, rope);
			out = out.start.min(range.start.0)..out.end.max(range.end.0);
		}
		debug!("(damage_zone)\nseed={seed:?}\n out={out:?}");
		(!out.is_empty()).then(|| out.map_unit(ByteOffset))
	}
}

/// The nearest of `dir` and its parents with an `.odoo_lsp` config, short of `ceiling` and `/`.
fn project_dir<'a>(dir: &'a Path, ceiling: Option<&Path>) -> Option<&'a Path> {
	dir.ancestors()
		.take_while(|dir| dir.parent().is_some() && ceiling != Some(*dir))
		.find(|dir| {
			[".odoo_lsp", ".odoo_lsp.json"]
				.iter()
				.any(|choice| dir.join(choice).is_file())
		})
}

#[cfg(test)]
mod tests;

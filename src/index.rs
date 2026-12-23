//! The main indexer for all language items, including [`Record`]s, QWeb [`Template`]s, and Owl [`Component`]s

use mini_moka::sync::Cache;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use dashmap::DashMap;
use derive_more::Deref;
use globwalk::FileType;
use ignore::Match;
use ignore::gitignore::Gitignore;
use lasso::ThreadedRodeo;
use rayon::iter::{IntoParallelIterator, ParallelIterator};
use smart_default::SmartDefault;
use tower_lsp_server::{Client, ls_types::*};
use xmlparser::{Token, Tokenizer};

use crate::prelude::*;

pub use crate::component::{Component, ComponentName};
use crate::model::{BASE_MODEL, FunctionIndex, Model, ModelBaseType, ModelIndex, ModelLocation, ModelType};
use crate::record::{Record, RecordMetadata};
use crate::template::{NewTemplate, gather_templates};
pub use crate::template::{Template, TemplateName};

pub mod access;
pub mod cache;
pub mod controller;
mod js;
mod module;
mod record;
pub(crate) mod symbol;
mod template;

pub use access::{AccessIndex, AccessRule, AccessRuleId};
pub use controller::{
	AuthType, ControllerClass, ControllerRoute, HttpMethod, ReadonlyValue, RouteConverter, RouteIndex, RouteParam,
	RoutePath, RouteType,
};
pub use js::JsQuery;
pub use module::ModuleEntry;
pub use record::{RecordId, SymbolMap, SymbolSet};
pub use symbol::{_G, _I, _P, _R, PathSymbol, Symbol};
pub use template::TemplateIndex;

pub type Interner = Wrapper<ThreadedRodeo>;

#[derive(Default, Deref)]
#[repr(transparent)]
pub struct Wrapper<T>(#[deref] T);

impl Interner {
	fn get_counter(&self) -> &'static DashMap<Spur, u32> {
		static COUNTER: std::sync::OnceLock<DashMap<Spur, u32>> = std::sync::OnceLock::new();
		COUNTER.get_or_init(|| DashMap::with_shard_amount(4))
	}
	pub fn get_or_intern<T: AsRef<str>>(&self, value: T) -> Spur {
		let out = self.0.get_or_intern(value);
		*self.get_counter().entry(out).or_default().value_mut() += 1;
		out
	}
	pub fn get_or_intern_path(&self, path: &Path) -> Spur {
		self.get_or_intern(path.to_string_lossy())
	}
}

#[derive(SmartDefault)]
pub struct Index {
	/// root -> module key -> module's relpath to root
	#[default(_code = "DashMap::with_shard_amount(4)")]
	pub roots: DashMap<PathBuf, HashMap<Symbol<ModuleEntry>, ModuleEntry>>,
	pub records: record::RecordIndex,
	pub templates: template::TemplateIndex,
	pub models: ModelIndex,
	pub functions: FunctionIndex,
	pub components: js::ComponentIndex,
	#[default(_code = "DashMap::with_shard_amount(4)")]
	pub widgets: DashMap<ImStr, MinLoc>,
	#[default(_code = "DashMap::with_shard_amount(4)")]
	pub actions: DashMap<ImStr, MinLoc>,
	/// Security access rules from ir.model.access.csv files
	pub access_rules: access::AccessIndex,
	/// Controller routes from @http.route() decorators
	pub routes: controller::RouteIndex,
	/// Discovered services from registry.category("services").add()
	#[default(_code = "crate::hook::ServiceIndex::with_builtins()")]
	pub services: crate::hook::ServiceIndex,
	/// Known hook definitions (built-in + discovered)
	#[default(_code = "crate::hook::HookIndex::with_builtins()")]
	pub hooks: crate::hook::HookIndex,
	/// ir.config_parameter key -> definition sites (XML records, config_parameter= kwargs, set_param() calls)
	#[default(_code = "DashMap::with_shard_amount(4)")]
	pub config_parameters: DashMap<ImStr, Vec<MinLoc>>,
	/// Directories holding the copy to use of modules that exist more than once below a root
	/// (git worktrees or plain copies next to each other), most recently chosen first.
	/// See [`Index::prefer_checkout_of`].
	pub(crate) preferred_checkouts: std::sync::RwLock<Vec<PathBuf>>,
	/// Counts requests to rebuild the index, so that a burst of them results in a single rebuild.
	pub(crate) refresh_requests: std::sync::atomic::AtomicU64,
	/// `index.vendored` of the project configuration, see [`NOT_INDEXED`].
	pub vendored: std::sync::atomic::AtomicBool,
	/// Models extended by modules that are *not* loaded, see
	/// [`get_unloaded_auto_install_for_model`](Self::get_unloaded_auto_install_for_model).
	#[default(_code = "DashMap::with_shard_amount(4)")]
	pub(crate) unloaded_module_extends: DashMap<ModuleName, Arc<HashSet<String>>>,
	/// JavaScript is useless to a Python-only session, so it is only indexed once a document that
	/// can refer to it (JS, XML) is opened.
	pub(crate) js_wanted: std::sync::atomic::AtomicBool,
	/// Modules whose JavaScript has been (or is being) indexed.
	#[default(_code = "DashMap::with_shard_amount(4)")]
	pub(crate) js_indexed: DashMap<ModuleName, ()>,
	/// Parts of loaded modules still to be indexed in the background, see [`Index::run_deferred`].
	#[default(_code = "queue()")]
	pub(crate) deferred: Queue<Deferred>,
	/// See [`Prewarm`]; only served while [`deferred`](Self::deferred) is empty.
	#[default(_code = "queue()")]
	pub(crate) prewarm: Queue<Prewarm>,
	/// JavaScript parts currently being indexed by [`Index::run_deferred`].
	pub(crate) deferred_js_inflight: std::sync::atomic::AtomicUsize,
	pub(crate) deferred_js_done: tokio::sync::Notify,
	/// Modules claimed (marked `loaded`) by a [`load_module`](Self::load_module) call that is still
	/// indexing them. Request handlers run in parallel, so another call depending on one of these
	/// must wait for [`modules_indexed`](Self::modules_indexed) instead of treating it as ready.
	#[default(_code = "DashMap::with_shard_amount(4)")]
	pub(crate) loading_modules: DashMap<ModuleName, ()>,
	/// Notified whenever entries leave [`loading_modules`](Self::loading_modules).
	pub(crate) modules_indexed: tokio::sync::Notify,
	/// Tracks auto_install modules that couldn't be loaded due to missing dependencies
	/// Maps module_name -> list of missing dependencies with their dependency chains
	#[default(_code = "DashMap::with_shard_amount(4)")]
	pub unloaded_auto_install: DashMap<ModuleName, Vec<(ModuleName, Vec<ModuleName>)>>,
	/// Cache for transitive dependencies to avoid recalculation
	#[default(_code = "DashMap::with_shard_amount(4)")]
	pub(crate) transitive_deps_cache: DashMap<ModuleName, HashSet<ModuleName>>,
	/// How often [`transitive_deps_cache`](Self::transitive_deps_cache) has been cleared.
	pub(crate) transitive_deps_age: std::sync::atomic::AtomicUsize,
	#[default(_code = "Cache::new(64)")]
	pub(crate) ast_cache: Cache<PathBuf, Arc<AstCacheItem>>,
	/// Types of what classes that are no models keep on `self`, by a hash of the class
	#[default(_code = "Cache::new(16384)")]
	pub(crate) class_types: Cache<u64, Option<crate::analyze::TypeId>>,
	/// How often what [`class_types`](Self::class_types) depends on has changed.
	pub(crate) class_types_age: std::sync::atomic::AtomicUsize,
	/// What Python files import, by a hash of the file
	#[default(_code = "Cache::new(1024)")]
	pub(crate) imports: Cache<u64, Arc<crate::analyze::ImportMap>>,
	/// Call graph for call hierarchy support
	pub call_graph: crate::call_graph::CallGraph,
}

/// Work handed to [`Index::run_deferred`]. The receiving end waits here until the server has
/// been initialized and that task takes it.
pub(crate) type Queue<T> = (
	tokio::sync::mpsc::UnboundedSender<T>,
	std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<T>>>,
);

fn queue<T>() -> Queue<T> {
	let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
	(sender, std::sync::Mutex::new(Some(receiver)))
}

pub struct AstCacheItem {
	pub tree: tree_sitter::Tree,
	pub rope: Rope,
	/// When the file was last changed, and its size.
	pub stamp: Option<(Option<std::time::SystemTime>, u64)>,
}

pub type ModuleName = Symbol<ModuleEntry>;

#[derive(serde::Serialize, serde::Deserialize)]
enum Output {
	// Nothing,
	Xml {
		records: Vec<Record>,
		metadata: Vec<Option<RecordMetadata>>,
		templates: Vec<NewTemplate>,
	},
	Models {
		path: PathSymbol,
		models: Vec<Model>,
		functions: Vec<NewFunction>,
		routes: Vec<controller::ControllerRoute>,
		config_parameters: Vec<(ImStr, MinLoc)>,
	},
	JsItems {
		components: HashMap<ComponentName, Component>,
		widgets: Vec<(ImStr, MinLoc)>,
		actions: Vec<(ImStr, MinLoc)>,
		services: Vec<crate::hook::ServiceDefinition>,
	},
	AccessRules {
		rules: Vec<access::AccessRule>,
	},
}

impl Index {
	pub fn insert_config_parameters(&self, entries: impl IntoIterator<Item = (ImStr, MinLoc)>) {
		for (key, loc) in entries {
			self.config_parameters.entry(key).or_default().push(loc);
		}
	}
	pub fn remove_config_parameters_of_path(&self, path: PathSymbol) {
		self.config_parameters.retain(|_, locs| {
			locs.retain(|loc| loc.path != path);
			!locs.is_empty()
		});
	}
	/// Forgets every root, module and everything indexed from them, so that the index can be
	/// rebuilt from what is on disk now. Reloading is cheap thanks to the persistent [`cache`];
	/// tracking where each entry came from well enough to remove it selectively is not.
	///
	/// [`preferred_checkouts`](Self::preferred_checkouts) survives: it is a user decision.
	pub fn clear(&self) {
		self.roots.clear();
		self.records.clear();
		self.templates.clear();
		self.models.clear();
		self.functions.clear();
		self.components.clear();
		self.widgets.clear();
		self.actions.clear();
		self.access_rules.clear();
		self.routes.clear();
		self.services.clear();
		self.hooks.clear();
		self.config_parameters.clear();
		self.unloaded_module_extends.clear();
		self.js_indexed.clear();
		self.unloaded_auto_install.clear();
		self.forget_transitive_dependencies();
		self.ast_cache.invalidate_all();
		self.class_types.invalidate_all();
		self.call_graph.clear();
	}
	/// To be called when a file or a model changed: the type of what a class keeps on `self` may
	/// come from any of them.
	pub(crate) fn forget_class_types(&self) {
		self.class_types_age.fetch_add(1, Relaxed);
	}
	pub fn delete_marked_entries(&self) {
		self.records.retain(|_, record| !record.deleted);
		self.models.retain(|_, model| !model.deleted);

		// Snapshot the surviving keys first. Calling `contains_key` (a shard read-lock)
		// while `iter_mut()` holds that same shard's write-lock deadlocks reentrantly as
		// soon as both land on the same shard — near-certain with only 4 shards.
		let live = self.models.iter().map(|entry| *entry.key()).collect::<HashSet<_>>();
		for mut model in self.models.iter_mut() {
			let before = model.ancestors.len();
			model.ancestors.retain(|key| live.contains(key));
			if model.ancestors.len() != before {
				model.fields = None;
				model.methods = None;
			}
		}
	}
	#[tracing::instrument(skip_all, fields(root=format!("{}", root.display())), ret)]
	pub async fn add_root(&self, root: &Path, client: Option<Client>) -> anyhow::Result<()> {
		if self.roots.contains_key(root) {
			return Ok(());
		}
		let discovery = std::time::Instant::now();

		let mut manifests = find_manifests(root);
		// The first copy of a module to be registered wins, so preferred checkouts go first.
		if let Ok(preferred) = self.preferred_checkouts.read()
			&& !preferred.is_empty()
		{
			manifests.sort_by_key(|manifest| {
				let checkout = manifest.parent().and_then(Path::parent);
				(preferred.iter().position(|dir| Some(dir.as_path()) == checkout)).unwrap_or(usize::MAX)
			});
		}
		let mut gitignore = ignore::gitignore::GitignoreBuilder::new(root);
		gitignore
			.add(".gitignore")
			.inspect(|err| warn!("error adding {root:?}/.gitignore: {err:?}"));
		let gitignore = gitignore
			.build()
			.inspect_err(|err| warn!("gitignore error for {root:?}: {err:?}"))
			.ok();

		for manifest in manifests {
			let Some(module_dir) = manifest.parent() else {
				continue;
			};
			fn matched_top_to_bottom(gitignore: &Gitignore, path: &Path) -> bool {
				let ancestors = path.ancestors().collect::<Vec<_>>();
				for ancestor in ancestors.into_iter().rev() {
					if let Match::Ignore(_) = gitignore.matched(ancestor, true) {
						return true;
					}
				}
				false
			}
			if let Some(true) = gitignore
				.as_ref()
				.map(|g| matched_top_to_bottom(g, module_dir.strip_prefix(root).unwrap()))
			{
				continue;
			}
			let module_name = module_dir.file_name().unwrap().to_string_lossy().to_string();
			let module_key = _I(&module_name);
			let module_path = ok!(
				module_dir.strip_prefix(root),
				"module_dir={:?} is not a subpath of root={:?}",
				module_dir,
				root
			);
			match self.roots.entry(root.into()).or_default().entry(module_key.into()) {
				std::collections::hash_map::Entry::Vacant(entry) => {
					let manifest_info = parse_manifest_info(&manifest)
						.inspect_err(|err| {
							warn!(
								"could not parse manifest for {}: {}",
								module_path.file_name().unwrap().display(),
								err
							)
						})
						.unwrap_or(ManifestInfo {
							dependencies: Box::new([]),
							auto_install: false,
						});
					let module = ModuleEntry {
						path: module_path
							.to_str()
							.unwrap_or_else(|| panic!("{}", format_loc!("non-utf8 path: {:?}", module_path)))
							.into(),
						dependencies: manifest_info.dependencies,
						auto_install: manifest_info.auto_install,
						loaded: Default::default(),
						loaded_dependents: Default::default(),
					};
					entry.insert(module);
				}
				std::collections::hash_map::Entry::Occupied(preexisting) => {
					if let (Some(client), "base") = (client.clone(), module_name.as_str()) {
						let duplicate_path = module_path
							.to_str()
							.unwrap_or_else(|| panic!("{}", format_loc!("non-utf8 path: {:?}", module_path)));
						tokio::spawn(Self::notify_duplicate_base(
							client,
							preexisting.get().path.clone(),
							duplicate_path.into(),
						));
					}
				}
			}
		}

		// Add implicit base dependencies to all modules
		self.add_implicit_base_dependencies();

		// Clear transitive dependencies cache since modules have been added/modified
		self.forget_transitive_dependencies();

		// After adding all modules in the root, check for auto_install modules with unsatisfied dependencies
		// We pass an empty set because no modules are loaded yet, this will identify all auto_install
		// modules and track those with missing dependencies
		debug!("Checking for auto_install modules after adding root");
		let auto_install_check = self.find_auto_install_modules(&HashSet::new());
		debug!("Found {} auto_install modules to check", auto_install_check.len());
		self.queue_prewarm(root);
		info!(
			"discovered {} modules under {} in {:?}",
			self.roots.get(root).map_or(0, |modules| modules.len()),
			root.display(),
			discovery.elapsed()
		);

		Ok(())
	}
	#[instrument(skip(self), ret)]
	pub async fn add_root_for_file(&self, path: &Path) {
		if self.find_module_of(path).is_some() {
			return;
		}

		debug!("oob: {}", path.display());
		let mut path = Some(path);
		while let Some(path_) = path {
			if tokio::fs::try_exists(path_.with_file_name("__manifest__.py"))
				.await
				.unwrap_or(false)
				&& let Some(file_path) = path_.parent().and_then(|p| p.parent())
			{
				_ = self
					.add_root(file_path, None)
					.await
					.inspect_err(|err| warn!("failed to add root {}:\n{err}", file_path.display()));
				return;
			}
			path = path_.parent();
		}
	}
	#[instrument(skip_all, ret, fields(path = path.display().to_string()))]
	pub(crate) async fn load_modules_for_document(&self, path: &Path) -> Option<()> {
		let module_name = self.find_module_of(path)?;

		self.load_module(module_name).await
	}
	fn forget_transitive_dependencies(&self) {
		self.transitive_deps_age.fetch_add(1, Relaxed);
		self.transitive_deps_cache.clear();
	}
	/// Resolve all transitive dependencies for a module
	pub fn resolve_transitive_dependencies(&self, module: ModuleName) -> HashSet<ModuleName> {
		// Check cache first
		if let Some(cached) = self.transitive_deps_cache.get(&module) {
			return cached.clone();
		}

		let age = self.transitive_deps_age.load(Relaxed);
		let mut dependencies = HashSet::new();
		let mut stack = vec![module];

		while let Some(current) = stack.pop() {
			// If we've already processed this module, skip it (handles circular deps)
			if !dependencies.insert(current) {
				continue;
			}

			// Find the module in any root
			for root in self.roots.iter() {
				if let Some(module_entry) = root.get(&current) {
					// Add all direct dependencies to the stack
					for &dep in module_entry.dependencies.iter() {
						if !dependencies.contains(&dep) {
							stack.push(dep);
						}
					}
					break;
				}
			}
		}

		// Cache the result, unless modules were added while it was gathered: it may lack them.
		self.transitive_deps_cache.insert(module, dependencies.clone());
		if self.transitive_deps_age.load(Relaxed) != age {
			self.transitive_deps_cache.remove(&module);
		}

		dependencies
	}

	pub fn lacks_dependency(&self, module: ModuleName, owner: ModuleName) -> bool {
		let declared = self.resolve_transitive_dependencies(module);
		!declared.contains(&owner) && declared.iter().all(|&module| self.is_module_available(module))
	}

	pub fn is_module_available(&self, module: ModuleName) -> bool {
		self.roots.iter().any(|root| root.contains_key(&module))
	}

	pub fn module_of_record(&self, xml_id: &str) -> Option<ModuleName> {
		let key = _G(xml_id)?;
		Some(self.records.get(&RecordId::from(key))?.module)
	}

	pub fn module_of_template(&self, name: &str) -> Option<ModuleName> {
		let key = _G(name)?;
		let template = self.templates.get(&TemplateName::from(key))?;
		let location = template.location.as_ref()?.path.to_path();
		self.find_module_of(&location)
	}

	/// Find the dependency chain from source module to target module
	/// Returns None if no path exists, or Some(path) where path includes both source and target
	fn find_dependency_chain(&self, source: ModuleName, target: ModuleName) -> Option<Vec<ModuleName>> {
		let mut visited = HashSet::new();
		let mut stack = vec![(source, vec![source])];

		while let Some((current, path)) = stack.pop() {
			if current == target {
				return Some(path);
			}

			if !visited.insert(current) {
				continue;
			}

			// Find the module in any root
			for root in self.roots.iter() {
				if let Some(module_entry) = root.get(&current) {
					for &dep in module_entry.dependencies.iter() {
						if !visited.contains(&dep) {
							let mut new_path = path.clone();
							new_path.push(dep);
							stack.push((dep, new_path));
						}
					}
					break;
				}
			}
		}

		None
	}
	/// Get all modules that are physically present in the filesystem
	pub fn get_all_available_modules(&self) -> HashSet<ModuleName> {
		let mut modules = HashSet::new();

		for root in self.roots.iter() {
			for &module_key in root.keys() {
				modules.insert(module_key);
			}
		}

		modules
	}

	/// Add implicit base dependency to all modules except base itself
	fn add_implicit_base_dependencies(&self) {
		let base_key: ModuleName = _I("base").into();

		// Only add implicit base dependencies if base module exists. It may live in another
		// root than the modules depending on it (e.g. odoo/addons next to custom addons).
		if !self.roots.iter().any(|root| root.contains_key(&base_key)) {
			return;
		}

		for mut root in self.roots.iter_mut() {
			let modules = root.value_mut();

			// Collect modules that need base dependency
			let mut updates = Vec::new();
			for (&module_key, module_entry) in modules.iter() {
				if module_key != base_key && !module_entry.dependencies.contains(&base_key) {
					let mut deps = module_entry.dependencies.to_vec();
					deps.push(base_key);
					updates.push((module_key, deps));
				}
			}

			// Apply updates
			for (module_key, new_deps) in updates {
				if let Some(entry) = modules.get_mut(&module_key) {
					entry.dependencies = new_deps.into_boxed_slice();
				}
			}
		}
	}

	/// Find all auto_install modules whose dependencies are satisfied by the given set of modules
	fn find_auto_install_modules(&self, loaded_modules: &HashSet<ModuleName>) -> Vec<ModuleName> {
		let mut auto_install_modules = Vec::new();

		// Get all available modules (not just loaded ones)
		let all_available_modules = self.get_all_available_modules();

		for root in self.roots.iter() {
			debug!("Checking root: {:?}", root.key());
			for (&module_key, module_entry) in root.iter() {
				debug!(
					"Checking module: {} auto_install={}",
					_R(module_key),
					module_entry.auto_install
				);
				if module_entry.auto_install && !loaded_modules.contains(&module_key) {
					// Get all transitive dependencies for this module
					let transitive_deps = self.resolve_transitive_dependencies(module_key);

					// Check if all transitive dependencies are available (not necessarily loaded)
					let missing_deps: Vec<ModuleName> = transitive_deps
						.iter()
						.filter(|&dep| *dep != module_key && !all_available_modules.contains(dep))
						.cloned()
						.collect();

					if missing_deps.is_empty() {
						// Now check if all transitive dependencies are loaded
						let unloaded_deps: Vec<ModuleName> = transitive_deps
							.iter()
							.filter(|&dep| *dep != module_key && !loaded_modules.contains(dep))
							.cloned()
							.collect();

						if unloaded_deps.is_empty() {
							debug!(
								"Module {} is auto_install and all transitive dependencies are loaded",
								_R(module_key)
							);
							auto_install_modules.push(module_key);
						} else {
							debug!(
								"Module {} is auto_install but not all transitive dependencies are loaded. Unloaded: {:?}",
								_R(module_key),
								unloaded_deps
							);
						}
					} else {
						debug!(
							"Module {} is auto_install but some transitive dependencies are not available. Missing: {:?}",
							_R(module_key),
							missing_deps
						);
						// Track this module as unloaded with its missing dependencies and their chains
						let missing_with_chains: Vec<(ModuleName, Vec<ModuleName>)> = missing_deps
							.into_iter()
							.map(|missing_dep| {
								let chain = self
									.find_dependency_chain(module_key, missing_dep)
									.unwrap_or_else(|| vec![module_key, missing_dep]);
								(missing_dep, chain)
							})
							.collect();
						self.unloaded_auto_install.insert(module_key, missing_with_chains);
					}
				}
			}
		}

		auto_install_modules
	}

	/// Check if there are any unloaded auto_install modules that might extend a model
	/// Returns the first unloaded auto_install module with its missing dependencies and chains
	pub fn get_unloaded_auto_install_for_model(
		&self,
		model_name: &str,
	) -> Option<(ModuleName, Vec<(ModuleName, Vec<ModuleName>)>)> {
		// This runs for every unresolved attribute of every diagnostics pass, so it must not
		// touch the sources: which models a module extends is read from its (persistently
		// cached) index, once per module, and the first batch is computed in parallel.
		let unknown = (self.unloaded_auto_install.iter())
			.map(|entry| *entry.key())
			.filter(|module| !self.unloaded_module_extends.contains_key(module))
			.filter_map(|module| {
				let root_path = self.find_root_from_module(module)?;
				let root = self.roots.get(&root_path)?;
				let module_dir = root_path.join(root.get(&module)?.path.as_str());
				Some((module, _I(root_path.to_string_lossy()), module_dir))
			})
			.collect::<Vec<_>>();
		let vendored = self.vendored.load(Relaxed);
		let extends = unknown
			.into_par_iter()
			.map(|(module, root, module_dir)| {
				let mut extended = HashSet::new();
				let effort = Effort::Index { parallel: false };
				let indexed = index_module(root, module, &module_dir, Part::Core, effort, vendored);
				for output in indexed.map(|(outputs, _)| outputs).unwrap_or_default() {
					let Output::Models { models, .. } = output else {
						continue;
					};
					for model in models {
						match model.type_ {
							ModelType::Base { ancestors, .. } => {
								extended.extend(ancestors.iter().map(|model| model.to_string()))
							}
							ModelType::Inherit(inherits) => {
								extended.extend(inherits.iter().map(|model| model.to_string()))
							}
						}
					}
				}
				(module, Arc::new(extended))
			})
			.collect::<Vec<_>>();
		for (module, extended) in extends {
			self.unloaded_module_extends.insert(module, extended);
		}

		for entry in self.unloaded_auto_install.iter() {
			let extends = self.unloaded_module_extends.get(entry.key());
			if extends.is_some_and(|extended| extended.contains(model_name)) {
				return Some((*entry.key(), entry.value().clone()));
			}
		}
		None
	}

	/// Waits until none of `modules` is being indexed by a concurrent [`load_module`](Self::load_module).
	async fn wait_for_modules(&self, modules: &[ModuleName]) {
		loop {
			// register interest before checking, so a notification in between is not lost
			let indexed = self.modules_indexed.notified();
			tokio::pin!(indexed);
			indexed.as_mut().enable();
			if !modules.iter().any(|module| self.loading_modules.contains_key(module)) {
				return;
			}
			indexed.await;
		}
	}
	/// Merges what was learned from one file into the index.
	fn apply_output(&self, outputs: Output) {
		match outputs {
			Output::Xml {
				records,
				metadata,
				templates,
			} => {
				self.insert_config_parameters(metadata.iter().flatten().filter_map(|meta| match meta {
					RecordMetadata::ConfigParameterKey { key, location } => Some((key.clone(), location.clone())),
					_ => None,
				}));
				self.records.append(records.into_iter().zip(metadata));
				self.templates.append(templates);
			}
			Output::Models {
				path,
				models,
				functions,
				routes,
				config_parameters,
			} => {
				self.models.append(path, false, &models);
				self.insert_config_parameters(config_parameters);
				// Index functions
				use crate::model::Function;
				self.functions.append(
					path,
					functions.into_iter().map(|f| {
						let name_sym: Symbol<Function> = _I(&f.name).into();
						(name_sym, f.location)
					}),
				);
				// Index controller routes
				for route in routes {
					self.routes.insert(route);
				}
			}
			Output::JsItems {
				components,
				widgets,
				actions,
				services,
			} => {
				self.components.extend(components);
				for (widget, loc) in widgets {
					if !self.widgets.contains_key(&widget) {
						self.widgets.insert(widget, loc);
					}
				}
				for (action, loc) in actions {
					if !self.actions.contains_key(&action) {
						self.actions.insert(action, loc);
					}
				}
				for service in services {
					self.services.add_or_update(service);
				}
			}
			Output::AccessRules { rules } => {
				self.access_rules.append(rules);
			}
		}
	}
	/// Queues every module of `root` for the background pre-warmer, unless the cache already
	/// holds all of them for the root's current checkout.
	fn queue_prewarm(&self, root: &Path) {
		if cache::dir().is_none() {
			return;
		}
		let vendored = self.vendored.load(Relaxed);
		let state = root_state(root);
		if let Some(state) = state
			&& cache::is_fresh(&prewarm_key(root, vendored), state)
		{
			debug!("{} is fully cached", root.display());
			return;
		}
		// One pre-warmer per root across all running servers. A session that finds the root taken
		// does not come back to it: everything it needs itself is indexed on demand anyway, and
		// should the other server exit early, the next server start picks up where it left off.
		let key = prewarm_key(root, vendored);
		let lock = cache::try_lock_job(&key);
		if lock.is_none() && cache::lock_is_supported() {
			debug!("another server is pre-warming {}", root.display());
			return;
		}
		let Some(modules) = self.roots.get(root) else { return };
		let root_key = _I(root.to_string_lossy());
		for (&module, entry) in modules.iter() {
			_ = (self.prewarm.0).send(Prewarm::Module(module, root_key, root.join(entry.path.as_str())));
		}
		_ = self.prewarm.0.send(Prewarm::RootDone {
			root: root.to_owned(),
			state,
			lock,
		});
	}
	/// Indexes the JavaScript of every module loaded so far, and of every module loaded from now on.
	/// Called when the first document that can refer to components, widgets, actions or
	/// services is opened.
	pub(crate) async fn ensure_js(&self) {
		self.js_wanted.store(true, Relaxed);
		let mut work = vec![];
		for root in self.roots.iter() {
			let root_display = root.key().to_string_lossy();
			for (&module_key, module) in root.iter() {
				if module.loaded.load(Relaxed) && self.js_indexed.insert(module_key, ()).is_none() {
					work.push((
						module_key,
						_I(&root_display),
						Path::new(&*root_display).join(&module.path),
					));
				}
			}
		}
		if work.is_empty() {
			self.await_deferred_js().await;
			return;
		}
		let started = std::time::Instant::now();
		let module_count = work.len();
		let vendored = self.vendored.load(Relaxed);
		let (results, mut outputs) = tokio::sync::mpsc::unbounded_channel();
		let indexer = tokio::task::spawn_blocking(move || {
			work.into_par_iter()
				.for_each_with(results, |results, (module_key, root_key, module_dir)| {
					let full = Effort::Index { parallel: true };
					if let Some((outputs, _)) =
						index_module(root_key, module_key, &module_dir, Part::Js, full, vendored)
					{
						_ = results.send(outputs);
					}
				});
		});
		while let Some(batch) = outputs.recv().await {
			for output in batch {
				self.apply_output(output);
			}
		}
		if let Err(err) = indexer.await {
			warn!("JavaScript indexer failed: {err}");
		}
		info!(
			"indexed the JavaScript of {module_count} modules in {:?}",
			started.elapsed()
		);
		self.await_deferred_js().await;
	}
	/// Waits for the JavaScript the background indexer had already claimed.
	async fn await_deferred_js(&self) {
		loop {
			let done = self.deferred_js_done.notified();
			tokio::pin!(done);
			done.as_mut().enable();
			if self.deferred_js_inflight.load(Relaxed) == 0 {
				return;
			}
			done.await;
		}
	}
	/// Indexes, one file at a time, whatever a module load left out because it was neither
	/// cached nor needed right away. The results end up in the persistent cache, so this is
	/// paid once per Odoo update; afterwards every part of every module loads from disk.
	///
	/// Deliberately sequential: it must never compete with the work a user is waiting for.
	pub async fn run_deferred(self: Arc<Self>) {
		let Some(mut deferred) = self.deferred.1.lock().ok().and_then(|mut receiver| receiver.take()) else {
			return;
		};
		let Some(mut prewarm) = self.prewarm.1.lock().ok().and_then(|mut receiver| receiver.take()) else {
			return;
		};
		let started = std::time::Instant::now();
		let mut parts = 0usize;
		// (indexed in the background, already up to date) for the root being pre-warmed
		let mut warmed = (0usize, 0usize);
		loop {
			tokio::select! {
				// what a loaded module is still missing always goes first
				biased;
				Some(part) = deferred.recv() => {
					self.index_deferred(part).await;
					parts += 1;
					if deferred.is_empty() {
						let elapsed = started.elapsed();
						info!("background indexing caught up: {parts} module parts so far, {elapsed:?} since start");
					}
				}
				Some(prewarm) = prewarm.recv() => self.prewarm(prewarm, &mut warmed).await,
				else => break,
			}
		}
	}
	/// Indexes one part a module load left out, and merges it into the index.
	async fn index_deferred(&self, (module_key, root_key, module_dir, part): Deferred) {
		let js = part == Part::Js;
		if js {
			// count first, claim second: `ensure_js` must never see neither
			self.deferred_js_inflight.fetch_add(1, Relaxed);
			if self.js_indexed.insert(module_key, ()).is_some() {
				self.deferred_js_inflight.fetch_sub(1, Relaxed);
				self.deferred_js_done.notify_waiters();
				return;
			}
		}
		let (effort, vendored) = (Effort::Index { parallel: false }, self.vendored.load(Relaxed));
		let outputs = tokio::task::spawn_blocking(move || {
			index_module(root_key, module_key, &module_dir, part, effort, vendored)
		})
		.await;
		if let Ok(Some((outputs, _))) = outputs {
			outputs.into_iter().for_each(|output| self.apply_output(output));
		}
		if js {
			self.deferred_js_inflight.fetch_sub(1, Relaxed);
			self.deferred_js_done.notify_waiters();
		}
	}
	/// Gets one module of a root into the persistent cache without loading it.
	async fn prewarm(&self, prewarm: Prewarm, (indexed, up_to_date): &mut (usize, usize)) {
		match prewarm {
			Prewarm::Module(module, root, module_dir) => {
				let vendored = self.vendored.load(Relaxed);
				let fresh = tokio::task::spawn_blocking(move || {
					[Part::Core, Part::Js, Part::Tests]
						.map(|part| index_module(root, module, &module_dir, part, Effort::Warm, vendored))
						.iter()
						.all(|warmed| matches!(warmed, Some((_, true))))
				})
				.await;
				match fresh {
					Ok(true) => *up_to_date += 1,
					_ => *indexed += 1,
				}
			}
			Prewarm::RootDone { root, state, lock } => {
				if let Some(state) = state {
					cache::store(&prewarm_key(&root, self.vendored.load(Relaxed)), state, &());
				}
				drop(lock);
				info!(
					"{} is fully cached: {indexed} modules indexed in the background, {up_to_date} were up to date",
					root.display()
				);
				(*indexed, *up_to_date) = (0, 0);
			}
		}
	}
	pub(crate) async fn load_module(&self, module_name: ModuleName) -> Option<()> {
		let already_claimed = {
			let root = self.find_root_from_module(module_name)?;
			let root = self.roots.get(&root)?;
			let path_module = root.get(&module_name)?;
			path_module.loaded.load(Relaxed)
		};
		if already_claimed {
			// possibly by a concurrent call which is still indexing it
			self.wait_for_modules(&[module_name]).await;
			return None;
		}

		let mut visited = std::collections::HashSet::new();
		// Modules claimed by another, possibly still running, load.
		let mut claimed_elsewhere: Vec<ModuleName> = Vec::new();
		// (module_key, root_key, module_dir) for modules that still need loading.
		// The `roots` shard read-guard is held only while snapshotting these owned
		// values, so the blocking globwalk below never runs while a `roots` lock is
		// held — otherwise it would stall any concurrent `add_root` writer.
		let mut work: Vec<(ModuleName, Spur, PathBuf)> = Vec::new();

		let mut stack = vec![(module_name, false)];
		while let Some((module_key, deps_done)) = stack.pop() {
			if !deps_done {
				if !visited.insert(module_key) {
					continue;
				}
				// Find the module and push dependencies first
				for root in self.roots.iter() {
					if let Some(module) = root.get(&module_key) {
						stack.push((module_key, true)); // revisit after deps
						for dep in module.dependencies.iter().rev() {
							if !visited.contains(dep) {
								stack.push((*dep, false));
							}
						}
						break;
					}
				}
			} else {
				// All dependencies processed: claim the module and snapshot the data
				// needed for the (blocking) filesystem walk, then release the guard.
				for root in self.roots.iter() {
					let Some(module) = root.get(&module_key) else {
						continue;
					};
					// Register as in-flight *before* claiming, so nobody can observe `loaded`
					// without also seeing that indexing has not finished yet.
					let newly_tracked = self.loading_modules.insert(module_key, ()).is_none();
					if module.loaded.compare_exchange(false, true, Relaxed, Relaxed) != Ok(false) {
						if newly_tracked {
							self.loading_modules.remove(&module_key);
						}
						claimed_elsewhere.push(module_key);
						break;
					}
					let root_display = root.key().to_string_lossy();
					let root_key = _I(&root_display);
					let module_dir = Path::new(&*root_display).join(&module.path);
					work.push((module_key, root_key, module_dir));
					break;
				}
			}
		}

		// Runs on every exit path (including cancellation), otherwise waiters would hang.
		let claimed = work.iter().map(|(module_key, ..)| *module_key).collect::<Vec<_>>();
		let indexing = scopeguard::guard(claimed, |claimed| {
			for module_key in claimed {
				self.loading_modules.remove(&module_key);
			}
			self.forget_class_types();
			self.modules_indexed.notify_waiters();
		});

		for (module_key, ..) in &work {
			trace!("{} depends on {}", _R(module_name), _R(*module_key));
			info!("{} depends on {}", _R(module_name), _R(*module_key));
		}

		// Index (or load from the persistent cache) module by module on rayon's bounded pool,
		// streaming each module's results back as soon as they are ready.
		enum Loaded {
			Outputs(Vec<Output>),
			/// The JavaScript of this module is in.
			Js(ModuleName),
			Deferred(Deferred),
		}
		let with_js = self.js_wanted.load(Relaxed);
		let work = (work.into_iter())
			.map(|(module_key, root_key, module_dir)| {
				// claim it, so that a concurrent `ensure_js` does not index it as well
				let js = with_js && self.js_indexed.insert(module_key, ()).is_none();
				(module_key, root_key, module_dir, js)
			})
			.collect::<Vec<_>>();
		let loading = std::time::Instant::now();
		let module_count = work.len();
		let vendored = self.vendored.load(Relaxed);
		let cache_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let cache_hits_ = Arc::clone(&cache_hits);
		let (results, mut outputs) = tokio::sync::mpsc::unbounded_channel();
		let indexer = tokio::task::spawn_blocking(move || {
			work.into_par_iter()
				.for_each_with(results, |results, (module_key, root_key, module_dir, js)| {
					let full = Effort::Index { parallel: true };
					let core = index_module(root_key, module_key, &module_dir, Part::Core, full, vendored);
					if let Some((outputs, cached)) = core {
						if cached {
							cache_hits_.fetch_add(1, Relaxed);
						}
						_ = results.send(Loaded::Outputs(outputs));
					}
					// The rest only comes along when it is free (cached) or already asked for.
					for part in [Part::Js, Part::Tests] {
						let effort = if part == Part::Js && js {
							full
						} else {
							Effort::CacheOnly
						};
						match index_module(root_key, module_key, &module_dir, part, effort, vendored) {
							Some((outputs, _)) => {
								_ = results.send(Loaded::Outputs(outputs));
								if part == Part::Js {
									_ = results.send(Loaded::Js(module_key));
								}
							}
							None => {
								_ = results.send(Loaded::Deferred((module_key, root_key, module_dir.clone(), part)))
							}
						}
					}
				});
		});

		while let Some(loaded) = outputs.recv().await {
			match loaded {
				Loaded::Outputs(batch) => batch.into_iter().for_each(|output| self.apply_output(output)),
				Loaded::Js(module_key) => _ = self.js_indexed.insert(module_key, ()),
				Loaded::Deferred(deferred) => _ = self.deferred.0.send(deferred),
			}
		}

		if let Err(err) = indexer.await {
			warn!("module indexer failed: {err}");
		}
		if module_count > 0 {
			info!(
				"{}: loaded {module_count} modules ({} from cache) in {:?}",
				_R(module_name),
				cache_hits.load(Relaxed),
				loading.elapsed()
			);
		}

		// Everything claimed here is indexed now; then make sure our other dependencies,
		// claimed by concurrent loads, are as well. Releasing first rules out circular waits.
		drop(indexing);
		self.wait_for_modules(&claimed_elsewhere).await;

		// After loading all requested modules, check for auto_install modules
		let mut all_loaded_modules = HashSet::new();
		for root in self.roots.iter() {
			for (&module_key, module_entry) in root.iter() {
				if module_entry.loaded.load(Relaxed) {
					all_loaded_modules.insert(module_key);
				}
			}
		}
		trace!(
			"Currently loaded modules: {:?}",
			all_loaded_modules.iter().map(|m| _R(*m)).collect::<Vec<_>>()
		);

		// Find and load auto_install modules
		let auto_install_candidates = self.find_auto_install_modules(&all_loaded_modules);
		if !auto_install_candidates.is_empty() {
			debug!(
				"Found {} auto_install candidates after loading modules",
				auto_install_candidates.len()
			);
			for auto_module in auto_install_candidates {
				trace!(
					"Auto-installing module {} because all dependencies are satisfied",
					_R(auto_module)
				);
				// Remove from unloaded_auto_install since it's now being loaded
				self.unloaded_auto_install.remove(&auto_module);
				// Recursively load auto_install modules
				Box::pin(self.load_module(auto_module)).await;
			}
		}

		Some(())
	}
	#[instrument(skip_all, fields(module))]
	pub(crate) fn discover_dependents_of(&self, module: ModuleName) -> Vec<ModuleName> {
		let mut dependents = HashMap::<ModuleName, HashSet<ModuleName>>::new();
		let mut all_modules = vec![];
		// First, collect all modules and their direct dependencies
		for root in self.roots.iter() {
			for (&module_key, module_entry) in root.iter() {
				all_modules.push(module_key);
				for dep in &module_entry.dependencies {
					dependents.entry(*dep).or_default().insert(module_key);
				}
			}
		}
		// Compute transitive dependents for each module
		let module_to_idx: HashMap<ModuleName, usize> = all_modules.iter().enumerate().map(|(i, m)| (*m, i)).collect();
		let mut graph = vec![vec![]; all_modules.len()];

		// Build the graph: for each module, add edges to its direct dependents
		for (i, module) in all_modules.iter().enumerate() {
			if let Some(deps) = dependents.get(module) {
				for dep in deps {
					if let Some(&dep_idx) = module_to_idx.get(dep) {
						graph[i].push(dep_idx);
					}
				}
			}
		}

		drop(module_to_idx);

		// DP/memoization for transitive dependents
		let mut memo: Vec<Option<HashSet<usize>>> = vec![None; all_modules.len()];

		fn dfs(idx: usize, graph: &Vec<Vec<usize>>, memo: &mut Vec<Option<HashSet<usize>>>) -> HashSet<usize> {
			debug_assert!(idx < memo.len());
			debug_assert!(idx < graph.len());
			if let Some(cached) = unsafe { memo.get_unchecked(idx) } {
				return cached.clone();
			}
			let mut result = HashSet::new();
			for &dep_idx in unsafe { graph.get_unchecked(idx) } {
				if dep_idx == idx {
					continue;
				}
				result.insert(dep_idx);
				result.extend(dfs(dep_idx, graph, memo));
			}
			memo[idx] = Some(result.clone());
			result
		}

		let idx = all_modules.iter().position(|&m| m == module).unwrap();
		dfs(idx, &graph, &mut memo)
			.into_iter()
			.map(|idx| all_modules[idx])
			.collect()
	}
	/// Inverse of [Index::load_module], useful for requests that work in the context of the larger codebase.
	pub(crate) async fn load_modules_dependent_on(&self, module_name: ModuleName) -> Option<()> {
		let root = self.find_root_from_module(module_name)?;
		{
			let root = self.roots.try_get_mut(&root).try_unwrap()?;
			let module = root.get(&module_name)?;
			if module.loaded_dependents.load(Relaxed) {
				return None;
			}
		}

		let mut tasks = self
			.discover_dependents_of(module_name)
			.into_iter()
			.map(|dep| self.load_module(dep))
			.collect::<FuturesUnordered<_>>();
		if !tasks.is_empty() {
			while tasks.next().await.is_some() {}
		}

		self.roots
			.get(&root)?
			.get(&module_name)?
			.loaded_dependents
			.store(true, Relaxed);
		Some(())
	}
	async fn notify_duplicate_base(client: Client, old_path: ImStr, new_path: PathBuf) {
		let resp = client
			.show_message_request(
				MessageType::WARNING,
				concat!(
					"Duplicate base module found. The language server's performance may be affected.\n",
					"Please configure your workspace (or .odoo_lsp) to only include one version of Odoo as described in the wiki.",
				)
				.to_string(),
				Some(vec![
					MessageActionItem {
						title: "Go to odoo-lsp wiki".to_string(),
						properties: Default::default(),
					},
					MessageActionItem {
						title: "Dismiss".to_string(),
						properties: Default::default(),
					},
					MessageActionItem {
						title: "Show conflicting modules".to_string(),
						properties: Default::default(),
					},
				]),
			)
			.await;
		match resp {
			Ok(Some(resp)) if resp.title == "Go to odoo-lsp wiki" => {
				_ = client
					.show_document(ShowDocumentParams {
						uri: Uri::from_str("https://github.com/Desdaemon/odoo-lsp/wiki#usage").unwrap(),
						external: Some(true),
						take_focus: None,
						selection: None,
					})
					.await;
			}
			Ok(Some(resp)) if resp.title == "Show conflicting modules" => {
				_ = client
					.show_document(ShowDocumentParams {
						uri: Uri::from_file_path(old_path.as_str()).unwrap(),
						external: Some(false),
						take_focus: Some(true),
						selection: None,
					})
					.await;
				_ = client
					.show_document(ShowDocumentParams {
						uri: Uri::from_file_path(&new_path).unwrap(),
						external: Some(false),
						take_focus: Some(false),
						selection: None,
					})
					.await;
			}
			_ => {}
		}
	}
	pub fn remove_root(&self, root: &Path) {
		self.roots.remove(root);
		for mut entry in self.records.iter_mut() {
			let module = _R(entry.module);
			if path_contains(root, module) {
				entry.deleted = true;
			}
		}

		for mut entry in self.models.iter_mut() {
			if let Some(ModelLocation(ref loc, _)) = entry.base
				&& path_contains(root, loc.path.to_path())
			{
				entry.deleted = true;
			}
		}
	}
	/// The directory of the module `path` is part of, and the one the index uses for that module.
	/// They differ when the module exists more than once below a root and another copy won.
	fn module_copies_of(&self, path: &Path) -> Option<(PathBuf, PathBuf)> {
		let module_dir = path
			.ancestors()
			.skip(1)
			.find(|dir| dir.join("__manifest__.py").is_file())?;
		let module: ModuleName = _G(module_dir.file_name()?.to_string_lossy())?.into();
		let root = self.roots.iter().find(|root| module_dir.starts_with(root.key()))?;
		let used = root.key().join(root.get(&module)?.path.as_str());
		Some((module_dir.to_owned(), used))
	}
	/// Whether a change to `path` on disk makes the index stale: a source file of a loaded module
	/// (of the copy in use), or a manifest, which changes the set of modules itself.
	pub fn is_indexed_source(&self, path: &Path) -> bool {
		let indexed = matches!(
			path.extension().and_then(|ext| ext.to_str()),
			Some("py" | "xml" | "js" | "csv")
		);
		if !indexed || self.find_root_of(path).is_none() {
			return false;
		}
		if path.file_name().is_some_and(|name| name == "__manifest__.py") {
			return true;
		}
		let Some((own, used)) = self.module_copies_of(path) else {
			return false;
		};
		own == used
			&& self.find_module_of(path).is_some_and(|module| {
				(self.roots.iter()).any(|root| root.get(&module).is_some_and(|entry| entry.loaded.load(Relaxed)))
			})
	}
	/// Whether `path` belongs to a copy of a module that the index does not use.
	pub fn is_shadowed(&self, path: &Path) -> bool {
		self.module_copies_of(path).is_some_and(|(own, used)| own != used)
	}
	/// Makes the checkout `path` belongs to (the directory holding its module) the preferred one
	/// for every module it provides. Returns whether that changes anything, in which case the
	/// index has to be rebuilt for the preference to take effect.
	pub fn prefer_checkout_of(&self, path: &Path) -> bool {
		let Some((own, used)) = self.module_copies_of(path) else {
			return false;
		};
		let (Some(checkout), true) = (own.parent(), own != used) else {
			return false;
		};
		let Ok(mut preferred) = self.preferred_checkouts.write() else {
			return false;
		};
		preferred.retain(|dir| dir != checkout);
		preferred.insert(0, checkout.to_owned());
		info!(
			"{} is now the preferred checkout (was {})",
			checkout.display(),
			used.display()
		);
		true
	}
	/// Has complexity of `O(len(self.roots))`
	pub fn find_module_of(&self, path: &Path) -> Option<ModuleName> {
		use std::path::Component;
		for entry in self.roots.iter() {
			if let Ok(path) = path.strip_prefix(entry.key()) {
				for component in path.components() {
					if let Component::Normal(norm) = component
						&& let Some(module) = _G(norm.to_string_lossy())
						&& entry.value().contains_key(&module)
					{
						return Some(module.into());
					}
				}
			}
		}

		None
	}

	#[tracing::instrument(skip_all, ret)]
	pub fn find_root_of(&self, path: &Path) -> Option<PathBuf> {
		for root_ in self.roots.iter() {
			if path.starts_with(root_.key()) {
				return Some(root_.key().to_owned());
			}
		}
		None
	}

	/// `path` relative to the root it is in, if it is in one.
	pub fn path_symbol(&self, path: &Path) -> Option<crate::index::PathSymbol> {
		let root = self.find_root_of(path)?;
		Some(PathSymbol::strip_root(_I(root.to_string_lossy()), path))
	}

	pub fn find_root_from_module(&self, key: ModuleName) -> Option<PathBuf> {
		for root in self.roots.iter() {
			if root.contains_key(&key) {
				return Some(root.key().to_owned());
			}
		}

		None
	}

	/// Resolves a Python module path like "odoo.addons.some_module.controllers.main" to its file path
	pub fn resolve_py_module(&self, module_path: &str) -> Option<PathBuf> {
		use tracing::debug;

		debug!("Resolving module path: {}", module_path);
		let parts: Vec<&str> = module_path.split('.').map(|s| s.trim()).collect();
		debug!("Module parts: {:?}", parts);

		// Handle odoo.addons.module_name.* pattern
		if parts.len() >= 3 && parts[0] == "odoo" && parts[1] == "addons" {
			let module_name = parts[2];
			let module_key = _G(module_name)?;
			debug!("Looking for module: {}", module_name);

			// Find the root and module entry
			for root_entry in self.roots.iter() {
				debug!("Checking root: {}", root_entry.key().display());
				if let Some(module_entry) = root_entry.get(&module_key) {
					let root_path = root_entry.key();
					let module_dir = root_path.join(&module_entry.path);
					debug!("Found module at: {}", module_dir.display());

					// Build the file path from remaining parts
					if parts.len() > 3 {
						let mut file_path = module_dir;
						for part in &parts[3..] {
							file_path = file_path.join(part);
						}
						file_path.set_extension("py");
						debug!("Checking file path: {}", file_path.display());

						if file_path.exists() {
							debug!("Found file: {}", file_path.display());
							return Some(file_path);
						} else {
							debug!("File does not exist: {}", file_path.display());
						}
					} else {
						// Just the module itself - look for __init__.py
						let init_path = module_dir.join("__init__.py");
						debug!("Checking init path: {}", init_path.display());
						if init_path.exists() {
							debug!("Found init file: {}", init_path.display());
							return Some(init_path);
						}
					}
				}
			}
		}

		debug!("Module resolution failed for: {}", module_path);
		None
	}
}

#[derive(Debug)]
struct ManifestInfo {
	dependencies: Box<[Symbol<ModuleEntry>]>,
	auto_install: bool,
}

fn parse_manifest_info(manifest: &Path) -> anyhow::Result<ManifestInfo> {
	query! {
		ManifestQuery(DependsList, AutoInstall);

	((dictionary
		(pair
			(string (string_content) @_depends)
			(list) @DEPENDS_LIST
		)
	) (#eq? @_depends "depends"))

	((dictionary
		(pair
			(string (string_content) @_auto_install)
			[(true) (false) (list)] @AUTO_INSTALL
		)
	) (#eq? @_auto_install "auto_install"))
	}

	let contents = test_utils::fs::read_to_string(manifest)?;
	let mut parser = python_parser();
	let ast = ok!(parser.parse(&contents, None));

	let mut cursor = QueryCursor::new();
	let root = ast.root_node();
	let mut deps = vec![];
	let mut auto_install = false;

	let mut captures = cursor.captures(ManifestQuery::query(), root, contents.as_bytes());
	while let Some((match_, idx)) = captures.next() {
		let capture = match_.captures[*idx];
		match ManifestQuery::from(capture.index) {
			Some(ManifestQuery::DependsList) => {
				let list_node = capture.node;
				let mut child_cursor = list_node.walk();
				for child in list_node.children(&mut child_cursor) {
					if child.kind() == "string" {
						let dep = &contents[child.byte_range().shrink(1)];
						deps.push(_I(dep).into());
					}
				}
			}
			Some(ManifestQuery::AutoInstall) => {
				let node = capture.node;
				auto_install = match node.kind() {
					"true" => true,
					"false" => false,
					_ => false,
				};
			}
			_ => {}
		}
	}

	Ok(ManifestInfo {
		dependencies: deps.into_boxed_slice(),
		auto_install,
	})
}

/// Parts of a module that are parsed at great cost for no benefit: vendored JavaScript
/// libraries (pdf.js, ace, ...) and migration scripts define no models, records or components
/// that other code refers to. A document the user actually opens is analysed regardless.
///
/// `index.vendored` in the project configuration indexes these as well.
const NOT_INDEXED: [&str; 3] = ["!static/lib/**", "!migrations/**", "!upgrades/**"];

/// Tests are a large part of a dependency closure, yet only matter for navigation into test code. They form their own [`Part`], kept out of the way of a cold start.
const TESTS: [&str; 2] = ["**/tests/**", "**/test/**"];

/// Finds the `__manifest__.py` of every module below `root`.
///
/// Modules do not nest, so a directory identified as a module is not searched any further:
/// globbing for `**/__manifest__.py` instead visits every asset and translation directory of
/// every module, on each server start.
fn find_manifests(root: &Path) -> Vec<PathBuf> {
	fn visit(dir: &Path, depth: usize, manifests: &mut Vec<PathBuf>) {
		let manifest = dir.join("__manifest__.py");
		if manifest.is_file() {
			manifests.push(manifest);
			return;
		}
		// symlinks are followed, so bound the descent instead of tracking cycles
		if depth == 0 {
			return;
		}
		let Ok(entries) = std::fs::read_dir(dir) else { return };
		for entry in entries.flatten() {
			let name = entry.file_name();
			if name.as_encoded_bytes().starts_with(b".") || name == "node_modules" || name == "__pycache__" {
				continue;
			}
			let path = entry.path();
			// `is_dir` follows symlinks, `DirEntry::file_type` does not
			if path.is_dir() {
				visit(&path, depth - 1, manifests);
			}
		}
	}
	let mut manifests = vec![];
	visit(root, 8, &mut manifests);
	manifests.sort();
	manifests
}

/// Modules are indexed, and cached, in independently loadable parts.
///
/// Loading a part from the cache is practically free, parsing it is not: only [`Part::Core`] is ever allowed to delay a cold
/// start. The others are loaded when cached, and otherwise indexed in the background by
/// [`Index::run_deferred`], or on demand by [`Index::ensure_js`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Part {
	/// Python, XML and access rules: what every session needs.
	Core,
	/// Components, widgets, actions and services; useless to Python.
	Js,
	/// Everything under `tests/`, of any language.
	Tests,
}

#[derive(Clone, Copy)]
enum Effort {
	/// Only answer from the persistent cache.
	CacheOnly,
	/// Parse on a cache miss; `parallel` spreads the files of the module over all cores.
	Index { parallel: bool },
	/// Make sure the cache has it, one file at a time, without decoding what is already there:
	/// for modules that are not (yet) loaded. Yields no outputs.
	Warm,
}

/// Lowest-priority background work: getting every module of a root into the persistent cache,
/// whether or not this session ever loads it. Odoo core and enterprise are shared by every
/// project on that version, so whichever session gets there first pays for all of them.
pub(crate) enum Prewarm {
	Module(ModuleName, Spur, PathBuf),
	/// Every module of `root` has been queued before this marker; `state` is what the root's
	/// version control looked like at that time.
	///
	/// Carries the root's pre-warm lock, so that it is held for as long as the modules queued
	/// before it are being worked on, and released right after.
	RootDone {
		root: PathBuf,
		state: Option<cache::Fingerprint>,
		lock: Option<cache::Lock>,
	},
}

/// Summarises the checkout state of a git root. `.git/index` is rewritten by every pull or
/// checkout, which is the only way such a root (an Odoo checkout) ever changes. Edits that
/// bypass git merely go unnoticed by the *pre-warmer*: loading a module always checks its files.
fn root_state(root: &Path) -> Option<cache::Fingerprint> {
	let mut state = cache::Fingerprint::default();
	for file in [".git/HEAD", ".git/index"] {
		let file = root.join(file);
		state.add(&file, &std::fs::metadata(&file).ok()?);
	}
	Some(state)
}

fn prewarm_key(root: &Path, vendored: bool) -> String {
	format!(
		"prewarmed{}\n{}",
		if vendored { "+vendored" } else { "" },
		root.display()
	)
}

/// A part of a module that was not cached and did not have to be indexed right away.
pub(crate) type Deferred = (ModuleName, Spur, PathBuf, Part);

/// Everything the index learns from one part of a module, straight from the persistent
/// [cache] when none of its files changed since it was built.
///
/// Returns the outputs and whether they came from the cache, or `None` on a
/// [`Effort::CacheOnly`] miss.
fn index_module(
	root: Spur,
	module: ModuleName,
	module_dir: &Path,
	part: Part,
	effort: Effort,
	vendored: bool,
) -> Option<(Vec<Output>, bool)> {
	enum Kind {
		Xml,
		Python,
		Js,
		AccessCsv,
		BaseModel,
	}

	let mut patterns = vec![];
	match part {
		Part::Core => patterns.extend(["**/*.xml", "**/*.py", "security/*.csv"]),
		Part::Js => patterns.push("**/*.js"),
		Part::Tests => {}
	}
	let tests = TESTS.map(|dir| [format!("{dir}/*.xml"), format!("{dir}/*.py"), format!("{dir}/*.js")]);
	let not_tests = TESTS.map(|dir| format!("!{dir}"));
	match part {
		Part::Tests => patterns.extend(tests.iter().flatten().map(String::as_str)),
		Part::Core | Part::Js => patterns.extend(not_tests.iter().map(String::as_str)),
	}
	if !vendored {
		patterns.extend(NOT_INDEXED);
	}

	// A single walk both discovers the files and fingerprints them.
	let mut files = vec![];
	let mut fingerprint = cache::Fingerprint::default();
	let walker = globwalk::GlobWalkerBuilder::from_patterns(module_dir, &patterns)
		.file_type(FileType::FILE | FileType::SYMLINK)
		.follow_links(true)
		.build();
	match walker {
		Ok(walker) => {
			for entry in walker {
				let entry = match entry {
					Ok(entry) => entry,
					Err(err) => {
						debug!("{err}");
						continue;
					}
				};
				let path = entry.into_path();
				let kind = match path.extension().and_then(|ext| ext.to_str()) {
					Some("xml") => Kind::Xml,
					Some("py") => Kind::Python,
					Some("js") => Kind::Js,
					// Only process ir.model.access.csv files
					Some("csv")
						if (path.file_name())
							.is_some_and(|name| name.to_string_lossy().contains("ir.model.access")) =>
					{
						Kind::AccessCsv
					}
					_ => continue,
				};
				if let Ok(meta) = std::fs::metadata(&path) {
					fingerprint.add(&path, &meta);
				}
				files.push((kind, path));
			}
		}
		Err(err) => warn!("could not walk {}: {err}", module_dir.display()),
	}
	if part == Part::Core
		&& _R(module) == BASE_MODEL
		&& let Some(orm_source) = find_orm_source(module_dir)
	{
		if let Ok(meta) = std::fs::metadata(&orm_source) {
			fingerprint.add(&orm_source, &meta);
		}
		files.push((Kind::BaseModel, orm_source));
	}

	// The root is part of every cached path, the module name of every cached record.
	let key = format!(
		"{part:?}{}\n{}\n{}\n{}",
		if vendored { "+vendored" } else { "" },
		_R(root),
		_R(module),
		module_dir.display()
	);
	if files.is_empty() {
		// nothing to parse, nothing worth a cache entry (most modules have no JS, many no tests)
		return Some((vec![], true));
	}
	if matches!(effort, Effort::Warm) && cache::is_fresh(&key, fingerprint) {
		return Some((vec![], true));
	}
	if !matches!(effort, Effort::Warm)
		&& let Some(outputs) = cache::load::<Vec<Output>>(&key, fingerprint)
	{
		trace!("{} {part:?} loaded from cache", _R(module));
		return Some((outputs, true));
	}
	let parallel = match effort {
		Effort::CacheOnly => return None,
		Effort::Index { parallel } => parallel,
		Effort::Warm => false,
	};

	// Other servers (or another task of this one) may be about to parse these very files.
	// One of us does it; the rest wait here and then find the finished entry.
	let contended = std::time::Instant::now();
	let _lock = cache::lock(&key);
	if matches!(effort, Effort::Warm) {
		if cache::is_fresh(&key, fingerprint) {
			return Some((vec![], true));
		}
	} else if let Some(outputs) = cache::load::<Vec<Output>>(&key, fingerprint) {
		trace!(
			"{} {part:?} was indexed elsewhere while waiting {:?}",
			_R(module),
			contended.elapsed()
		);
		return Some((outputs, true));
	}

	let index_file = |(kind, path): (Kind, PathBuf)| {
		let output = match kind {
			Kind::Xml => add_root_xml(root, path, module),
			Kind::Python => add_root_py(root, path, module),
			Kind::Js => js::add_root_js(root, path),
			Kind::AccessCsv => add_root_csv(root, path, module),
			Kind::BaseModel => add_base_model(path),
		};
		output.inspect_err(|err| warn!("task failed: {err}")).ok()
	};
	let outputs = if parallel {
		files.into_par_iter().filter_map(index_file).collect::<Vec<_>>()
	} else {
		files.into_iter().filter_map(index_file).collect::<Vec<_>>()
	};
	cache::store(&key, fingerprint, &outputs);
	if matches!(effort, Effort::Warm) {
		return Some((vec![], false));
	}
	Some((outputs, false))
}

fn add_root_xml(root: Spur, path: PathBuf, module_name: ModuleName) -> anyhow::Result<Output> {
	let path_uri = PathSymbol::strip_root(root, &path);
	let file = ok!(
		test_utils::fs::read_to_string(&path),
		"Could not read {}",
		path.display()
	);
	let mut reader = Tokenizer::from(file.as_ref());
	let mut records = vec![];
	let mut metadata = vec![];
	let mut templates = vec![];
	let rope = Rope::from_str(&file);
	let rope = rope.slice(..);
	loop {
		match reader.next() {
			Some(Ok(Token::ElementStart { local, span, .. })) => match local.as_str() {
				"record" => {
					if let Some((record, meta)) =
						Record::from_reader(ByteOffset(span.start()), module_name, path_uri, &mut reader, rope)?
					{
						records.push(record);
						metadata.push(meta);
					}
				}
				"template" => {
					if let Some((template, meta)) =
						Record::template(ByteOffset(span.start()), module_name, path_uri, &mut reader, rope)?
					{
						records.push(template);
						metadata.push(meta);
					} else {
						gather_templates(path_uri, &mut reader, rope, &mut templates, true)?;
					}
				}
				"menuitem" => {
					if let Some((menuitem, meta)) =
						Record::menuitem(ByteOffset(span.start()), module_name, path_uri, &mut reader, rope)?
					{
						records.push(menuitem);
						metadata.push(meta);
					}
				}
				"templates" => {
					gather_templates(path_uri, &mut reader, rope, &mut templates, false)?;
				}
				"function" => {
					for (record, meta) in Record::from_update_xmlids(module_name, path_uri, &mut reader, rope) {
						records.push(record);
						metadata.push(meta);
					}
				}
				_ => {}
			},
			None => break,
			Some(Err(err)) => {
				debug!("error parsing {}:\n{err}", path.display());
				break;
			}
			_ => {}
		}
	}

	Ok(Output::Xml {
		records,
		metadata,
		templates,
	})
}

/// Parse an ir.model.access.csv file and extract access rules.
///
/// CSV format: id,name,model_id:id,group_id:id,perm_read,perm_write,perm_create,perm_unlink
fn add_root_csv(root: Spur, path: PathBuf, module_name: ModuleName) -> anyhow::Result<Output> {
	use access::{AccessRule, parse_csv_bool, parse_group_ref, parse_model_ref};

	let path_uri = PathSymbol::strip_root(root, &path);
	let file = ok!(
		test_utils::fs::read_to_string(&path),
		"Could not read {}",
		path.display()
	);
	let rope = Rope::from_str(&file);

	let mut rules = vec![];
	let mut lines = file.lines().enumerate();

	// Parse header to understand column positions
	let Some((_, header)) = lines.next() else {
		return Ok(Output::AccessRules { rules });
	};

	let headers: Vec<&str> = header.split(',').map(|s| s.trim()).collect();

	// Find column indices (handle different column orders)
	let id_idx = headers.iter().position(|&h| h == "id");
	let name_idx = headers.iter().position(|&h| h == "name");
	let model_idx = headers.iter().position(|&h| h == "model_id:id" || h == "model_id/id");
	let group_idx = headers.iter().position(|&h| h == "group_id:id" || h == "group_id/id");
	let read_idx = headers.iter().position(|&h| h == "perm_read");
	let write_idx = headers.iter().position(|&h| h == "perm_write");
	let create_idx = headers.iter().position(|&h| h == "perm_create");
	let unlink_idx = headers.iter().position(|&h| h == "perm_unlink");

	// Require at minimum id and model_id columns
	let (Some(id_idx), Some(model_idx)) = (id_idx, model_idx) else {
		debug!("CSV file {} missing required columns (id, model_id:id)", path.display());
		return Ok(Output::AccessRules { rules });
	};

	for (line_num, line) in lines {
		let line = line.trim();
		if line.is_empty() || line.starts_with('#') {
			continue;
		}

		// Parse CSV fields (basic CSV parsing - handles quoted fields)
		let fields = parse_csv_line(line);
		if fields.len() <= id_idx.max(model_idx) {
			continue;
		}

		let id = fields[id_idx].trim();
		if id.is_empty() {
			continue;
		}

		// Parse model reference (e.g., "model_sale_order" -> "sale.order")
		let model_ref = fields.get(model_idx).map(|s| s.trim()).unwrap_or("");
		let Some(model_name) = parse_model_ref(model_ref) else {
			debug!("Could not parse model_id '{}' in {}", model_ref, path.display());
			continue;
		};

		let name = name_idx.and_then(|i| fields.get(i)).map(|s| s.trim()).unwrap_or(id);

		// Parse group reference
		let group_id = group_idx
			.and_then(|i| fields.get(i))
			.map(|s| s.trim())
			.filter(|s| !s.is_empty())
			.map(|g| {
				let qualified = parse_group_ref(g, module_name);
				_I(&qualified).into()
			});

		// Parse permissions
		let perm_read = read_idx
			.and_then(|i| fields.get(i))
			.map(|s| parse_csv_bool(s))
			.unwrap_or(false);
		let perm_write = write_idx
			.and_then(|i| fields.get(i))
			.map(|s| parse_csv_bool(s))
			.unwrap_or(false);
		let perm_create = create_idx
			.and_then(|i| fields.get(i))
			.map(|s| parse_csv_bool(s))
			.unwrap_or(false);
		let perm_unlink = unlink_idx
			.and_then(|i| fields.get(i))
			.map(|s| parse_csv_bool(s))
			.unwrap_or(false);

		// Calculate line range for location
		let rope_slice = rope.slice(..);
		let line_start = rope_slice.line_to_byte_idx(line_num, LINE_TYPE);
		let num_lines = rope_slice.len_lines(LINE_TYPE);
		let line_end = if line_num + 1 < num_lines {
			rope_slice.line_to_byte_idx(line_num + 1, LINE_TYPE)
		} else {
			file.len()
		};
		let start = rope_conv(ByteOffset(line_start), rope_slice);
		let end = rope_conv(ByteOffset(line_end.saturating_sub(1)), rope_slice);

		rules.push(AccessRule {
			id: id.into(),
			module: module_name,
			name: name.into(),
			model_id: _I(&model_name).into(),
			group_id,
			perm_read,
			perm_write,
			perm_create,
			perm_unlink,
			location: MinLoc {
				path: path_uri,
				range: Range { start, end },
			},
			deleted: false,
		});
	}

	Ok(Output::AccessRules { rules })
}

/// Parse a CSV line, handling quoted fields.
fn parse_csv_line(line: &str) -> Vec<&str> {
	let mut fields = vec![];
	let mut start = 0;
	let mut in_quotes = false;
	let bytes = line.as_bytes();

	for (i, &byte) in bytes.iter().enumerate() {
		match byte {
			b'"' => in_quotes = !in_quotes,
			b',' if !in_quotes => {
				fields.push(&line[start..i]);
				start = i + 1;
			}
			_ => {}
		}
	}
	// Don't forget the last field
	if start <= line.len() {
		fields.push(&line[start..]);
	}
	fields
}

#[rustfmt::skip]
query! {
	#[derive(Debug, PartialEq, Eq)]
	ModelQuery(Model, Name, BaseClass);
((class_definition
  (argument_list [
    (identifier) @BASE_CLASS
    (attribute
      (identifier) @_models (identifier) @BASE_CLASS) ])
  (block
    (expression_statement
      (assignment (identifier) @NAME)) )) @MODEL
  (#eq? @_models "models")
  (#match? @BASE_CLASS "^(Transient|Abstract)?Model$")
  (#match? @NAME "^_(name|inherits?)$"))
}

// Query for extracting controller routes from @http.route() and @route() decorators.
//
// This captures:
// - Controller class name and parent class
// - Route decorator with arguments
// - Method definition with name and parameters
//
// IMPORTANT: Predicates MUST be inside the outer parentheses to be evaluated.
#[rustfmt::skip]
query! {
	RouteQuery(ControllerClass, ParentClass, RouteDecorator, RouteArgs, MethodDef, MethodName, MethodParams);

// Pattern 1: @http.route('/path', ...) decorator
((class_definition
  name: (identifier) @CONTROLLER_CLASS
  superclasses: (argument_list (_) @PARENT_CLASS)?
  body: (block
    (decorated_definition
      (decorator
        (call
          function: (attribute
            object: (identifier) @_http
            attribute: (identifier) @_route)
          arguments: (argument_list) @ROUTE_ARGS) @ROUTE_DECORATOR)
      (function_definition
        name: (identifier) @METHOD_NAME
        parameters: (parameters) @METHOD_PARAMS) @METHOD_DEF)))
  (#eq? @_http "http")
  (#eq? @_route "route"))

// Pattern 2: @route('/path', ...) decorator (from odoo.http import route)
((class_definition
  name: (identifier) @CONTROLLER_CLASS
  superclasses: (argument_list (_) @PARENT_CLASS)?
  body: (block
    (decorated_definition
      (decorator
        (call
          function: (identifier) @_route
          arguments: (argument_list) @ROUTE_ARGS) @ROUTE_DECORATOR)
      (function_definition
        name: (identifier) @METHOD_NAME
        parameters: (parameters) @METHOD_PARAMS) @METHOD_DEF)))
  (#eq? @_route "route"))
}

#[rustfmt::skip]
query! {
	BaseModelQuery(Class);
((class_definition (identifier) @_BaseModel) @CLASS
  (#eq? @_BaseModel "BaseModel"))
}

#[rustfmt::skip]
query! {
	ConfigParameterQuery(Key);

((call
  (attribute (_) (identifier) @_set_param)
  (argument_list . (string) @KEY))
  (#eq? @_set_param "set_param"))

((keyword_argument
  (identifier) @_config_parameter
  (string) @KEY)
  (#eq? @_config_parameter "config_parameter"))
}

fn add_root_py(root: Spur, path: PathBuf, module: ModuleName) -> anyhow::Result<Output> {
	let contents = ok!(
		test_utils::fs::read_to_string(&path),
		"Could not read {}",
		path.display()
	);

	let path = PathSymbol::strip_root(root, &path);
	// Parse once: this runs for every Python file of every loaded module.
	let ast = parse_python(&contents)?;
	let (models, config_parameters) = index_models_with_config_parameters_in(&ast, &contents)?;
	let config_parameters = config_parameters
		.into_iter()
		.map(|(key, range)| (key, MinLoc { path, range }))
		.collect();
	let functions = index_functions_in(&ast, contents.as_bytes(), path).unwrap_or_default();
	let routes = index_controllers_in(&ast, contents.as_bytes(), path, module).unwrap_or_default();
	Ok(Output::Models {
		path,
		models,
		functions,
		routes,
		config_parameters,
	})
}

fn find_orm_source(base_module_dir: &Path) -> Option<PathBuf> {
	let package = base_module_dir.parent()?.parent()?;
	[package.join("models.py"), package.join("orm").join("models.py")]
		.into_iter()
		.find(|candidate| candidate.is_file())
}

fn add_base_model(path: PathBuf) -> anyhow::Result<Output> {
	let contents = ok!(
		test_utils::fs::read_to_string(&path),
		"Could not read {}",
		path.display()
	);
	let root = _I(path.parent().unwrap_or(&path).to_string_lossy());
	Ok(Output::Models {
		path: PathSymbol::strip_root(root, &path),
		models: index_base_model(&contents)?,
		functions: vec![],
		routes: vec![],
		config_parameters: vec![],
	})
}

fn index_base_model(contents: &str) -> anyhow::Result<Vec<Model>> {
	let mut parser = tree_sitter::Parser::new();
	parser.set_language(&tree_sitter_python::LANGUAGE.into())?;
	let ast = parser
		.parse(contents, None)
		.ok_or_else(|| anyhow!("{} AST not parsed", loc!()))?;

	let mut cursor = QueryCursor::new();
	let mut matches = cursor.matches(BaseModelQuery::query(), ast.root_node(), contents.as_bytes());
	let mut models = vec![];
	while let Some(match_) = matches.next() {
		for class in match_.nodes_for_capture_index(BaseModelQuery::Class as _) {
			models.push(Model {
				type_: ModelType::Inherit(vec![BASE_MODEL.into()]),
				range: span_conv(class.range()),
				byte_range: class.byte_range().map_unit(ByteOffset),
				// `BaseModel` itself is never persisted
				base_type: ModelBaseType::AbstractModel,
			});
		}
	}
	Ok(models)
}

pub fn index_models(contents: &str) -> anyhow::Result<Vec<Model>> {
	Ok(index_models_with_config_parameters(contents)?.0)
}

/// An `ir.config_parameter` key and the range of its defining string literal.
pub type ConfigParameterDef = (ImStr, Range);

/// Also collects `ir.config_parameter` keys defined by `set_param('key', ..)` calls
/// and `config_parameter='key'` field kwargs, reusing the same AST.
pub fn index_models_with_config_parameters(contents: &str) -> anyhow::Result<(Vec<Model>, Vec<ConfigParameterDef>)> {
	let ast = parse_python(contents)?;
	index_models_with_config_parameters_in(&ast, contents)
}

/// Parses a whole Python source file; pair with the `*_in` indexers to parse a file only once.
pub fn parse_python(contents: &str) -> anyhow::Result<tree_sitter::Tree> {
	python_parser()
		.parse(contents, None)
		.ok_or_else(|| anyhow!("{} AST not parsed", loc!()))
}

/// [`index_models_with_config_parameters`] on an already parsed `ast` of `contents`.
pub fn index_models_with_config_parameters_in(
	ast: &tree_sitter::Tree,
	contents: &str,
) -> anyhow::Result<(Vec<Model>, Vec<ConfigParameterDef>)> {
	let query = ModelQuery::query();
	let mut cursor = QueryCursor::new();

	let mut models = HashMap::new();
	struct NewModel<'a> {
		range: tree_sitter::Range,
		byte_range: ByteRange,
		name: Option<&'a str>,
		inherits: Vec<&'a str>,
		base_type: ModelBaseType,
	}
	let mut matches = cursor.matches(query, ast.root_node(), contents.as_bytes());
	while let Some(match_) = matches.next() {
		let model_node = match_
			.nodes_for_capture_index(ModelQuery::Model as _)
			.next()
			.ok_or_else(|| errloc!("model_node"))?;
		let capture = match_
			.nodes_for_capture_index(ModelQuery::Name as _)
			.next()
			.ok_or_else(|| errloc!("capture"))?;

		// Get the base class type (Model, TransientModel, AbstractModel)
		let base_type = match_
			.nodes_for_capture_index(ModelQuery::BaseClass as _)
			.next()
			.map(|node| ModelBaseType::from_class_name(&contents[node.byte_range()]))
			.unwrap_or_default();

		let model = models.entry(model_node.id()).or_insert_with(|| NewModel {
			name: None,
			range: model_node.range(),
			byte_range: model_node.byte_range().map_unit(ByteOffset),
			inherits: vec![],
			base_type,
		});
		match &contents[capture.byte_range()] {
			"_name" => {
				let Some(name_decl) = capture.python_next_named_sibling() else {
					continue;
				};
				if name_decl.kind() == "string" {
					let name = name_decl.byte_range().shrink(1);
					if name.is_empty() {
						continue;
					}
					model.name = Some(&contents[name]);
				}
			}
			"_inherit" => {
				let Some(inherit_decl) = capture.python_next_named_sibling() else {
					continue;
				};
				match inherit_decl.kind() {
					"string" => {
						let inherit = inherit_decl.byte_range().shrink(1);
						if !inherit.is_empty() {
							model.inherits.push(&contents[inherit]);
						}
					}
					"list" => {
						for maybe_inherit_decl in inherit_decl.named_children(&mut inherit_decl.walk()) {
							if maybe_inherit_decl.kind() == "string" {
								let inherit = maybe_inherit_decl.byte_range().shrink(1);
								if !inherit.is_empty() {
									model.inherits.push(&contents[inherit]);
								}
							}
						}
					}
					_ => {
						continue;
					}
				}
			}
			"_inherits" => {
				let Some(inherit_dict) = capture.python_next_named_sibling() else {
					continue;
				};
				if inherit_dict.kind() != "dictionary" {
					continue;
				}
				for pair in inherit_dict.named_children(&mut inherit_dict.walk()) {
					if pair.kind() != "pair" {
						continue;
					}
					let key = pair.python_nth_named_child::<0>().expect("key");
					if key.kind() == "string" {
						model.inherits.push(&contents[key.byte_range().shrink(1)]);
					}
				}
			}
			_ => {}
		}
	}

	let models = models.into_values().flat_map(|mut model| {
		let mut has_primary = false;
		if !model.inherits.is_empty() {
			// Rearranges the primary inherit to the first index
			if let Some(base) = &model.name
				&& let Some(position) = model.inherits.iter().position(|inherit| inherit == base)
			{
				model.inherits.swap(position, 0);
				has_primary = true;
			}
		}
		let inherits = model.inherits.into_iter().map(Into::into).collect::<Vec<_>>();
		let range = span_conv(model.range);
		let byte_range = model.byte_range;
		let base_type = model.base_type;
		match (inherits.is_empty(), model.name) {
			(false, None) => Some(Model {
				range,
				byte_range,
				// if _name is not defined and _inherit = [A, B, C], A is considered the inherit base by default
				type_: ModelType::Inherit(inherits),
				base_type,
			}),
			(true, None) => None,
			(_, Some(base)) => {
				if has_primary {
					Some(Model {
						range,
						byte_range,
						type_: ModelType::Inherit(inherits),
						base_type,
					})
				} else {
					Some(Model {
						type_: ModelType::Base {
							name: base.into(),
							ancestors: inherits,
						},
						range,
						byte_range,
						base_type,
					})
				}
			}
		}
	});
	let models = models.collect();

	let query = ConfigParameterQuery::query();
	let mut cursor = QueryCursor::new();
	let mut config_parameters = vec![];
	let mut matches = cursor.matches(query, ast.root_node(), contents.as_bytes());
	while let Some(match_) = matches.next() {
		for key_node in match_.nodes_for_capture_index(ConfigParameterQuery::Key as _) {
			let key = &contents[key_node.byte_range().shrink(1)];
			// skip f-strings, concatenations and empty keys
			if key.is_empty() || key.contains(['\'', '"', '{', '}']) {
				continue;
			}
			config_parameters.push((ImStr::from(key), span_conv(key_node.range())));
		}
	}

	Ok((models, config_parameters))
}

/// Struct representing a newly discovered module-level function
#[derive(serde::Serialize, serde::Deserialize)]
pub struct NewFunction {
	pub name: ImStr,
	pub location: MinLoc,
}

// Module-level (freestanding) functions. Lives here rather than with the other Python queries
// because what it matches ends up in the persistent index cache, see `build.rs`.
#[rustfmt::skip]
query! {
	ModuleFunction(FuncName, FuncBody);

(module
  (function_definition
    name: (identifier) @FUNC_NAME) @FUNC_BODY)

(module
  (decorated_definition
    (function_definition
      name: (identifier) @FUNC_NAME)) @FUNC_BODY)
}

/// Index module-level functions from Python content
pub fn index_functions(contents: &[u8], path: PathSymbol) -> anyhow::Result<Vec<NewFunction>> {
	let ast = python_parser()
		.parse(contents, None)
		.ok_or_else(|| anyhow!("{} AST not parsed", loc!()))?;
	index_functions_in(&ast, contents, path)
}

/// [`index_functions`] on an already parsed `ast` of `contents`.
pub fn index_functions_in(
	ast: &tree_sitter::Tree,
	contents: &[u8],
	path: PathSymbol,
) -> anyhow::Result<Vec<NewFunction>> {
	use tracing::trace;

	let query = ModuleFunction::query();
	let mut cursor = QueryCursor::new();

	let mut functions = Vec::new();
	let mut matches = cursor.matches(query, ast.root_node(), contents);

	trace!("index_functions: parsing {:?}", path);
	let mut match_count = 0;

	while let Some(match_) = matches.next() {
		match_count += 1;
		trace!(
			"index_functions: found match {} with {} captures",
			match_count,
			match_.captures.len()
		);
		let Some(name_node) = match_.nodes_for_capture_index(ModuleFunction::FuncName as _).next() else {
			continue;
		};

		let Some(body_node) = match_.nodes_for_capture_index(ModuleFunction::FuncBody as _).next() else {
			continue;
		};

		let name = String::from_utf8_lossy(&contents[name_node.byte_range()]);
		trace!("index_functions: found function '{}'", name);
		functions.push(NewFunction {
			name: ImStr::from(name.as_ref()),
			location: MinLoc {
				path,
				range: span_conv(body_node.range()),
			},
		});
	}

	Ok(functions)
}

/// Index controller routes from Python content.
///
/// This function parses Python files looking for `@http.route()` and `@route()` decorators
/// on methods within controller classes.
pub fn index_controllers(
	contents: &[u8],
	path: PathSymbol,
	module: ModuleName,
) -> anyhow::Result<Vec<controller::ControllerRoute>> {
	let ast = python_parser()
		.parse(contents, None)
		.ok_or_else(|| anyhow!("{} AST not parsed", loc!()))?;
	index_controllers_in(&ast, contents, path, module)
}

/// [`index_controllers`] on an already parsed `ast` of `contents`.
pub fn index_controllers_in(
	ast: &tree_sitter::Tree,
	contents: &[u8],
	path: PathSymbol,
	module: ModuleName,
) -> anyhow::Result<Vec<controller::ControllerRoute>> {
	use controller::{ControllerRoute, parse_url_params};
	use tracing::trace;

	let query = RouteQuery::query();
	let mut cursor = QueryCursor::new();

	let mut routes = Vec::new();
	let mut matches = cursor.matches(query, ast.root_node(), contents);

	trace!("index_controllers: parsing {:?}", path);

	while let Some(match_) = matches.next() {
		// Extract controller class name
		let Some(class_node) = match_.nodes_for_capture_index(RouteQuery::ControllerClass as _).next() else {
			continue;
		};
		let controller_class = ImStr::from(String::from_utf8_lossy(&contents[class_node.byte_range()]).as_ref());

		// Extract parent class (if any)
		let parent_class = match_
			.nodes_for_capture_index(RouteQuery::ParentClass as _)
			.next()
			.map(|n| String::from_utf8_lossy(&contents[n.byte_range()]).to_string());

		// Extract route decorator arguments
		let Some(route_args_node) = match_.nodes_for_capture_index(RouteQuery::RouteArgs as _).next() else {
			continue;
		};

		// Extract decorator node for location
		let Some(decorator_node) = match_.nodes_for_capture_index(RouteQuery::RouteDecorator as _).next() else {
			continue;
		};

		// Extract method name
		let Some(method_name_node) = match_.nodes_for_capture_index(RouteQuery::MethodName as _).next() else {
			continue;
		};
		let method_name = ImStr::from(String::from_utf8_lossy(&contents[method_name_node.byte_range()]).as_ref());

		// Extract method parameters
		let method_params = match_
			.nodes_for_capture_index(RouteQuery::MethodParams as _)
			.next()
			.map(|n| extract_method_params(n, contents))
			.unwrap_or_default();

		// Parse route decorator arguments
		let route_info = parse_route_args(route_args_node, contents);

		// Create routes for each path
		for route_path in &route_info.paths {
			let params = parse_url_params(route_path);

			routes.push(ControllerRoute {
				path: route_path.clone(),
				paths: route_info.paths.clone(),
				route_type: route_info.route_type,
				auth: route_info.auth,
				methods: route_info.methods.clone(),
				csrf: route_info.csrf,
				cors: route_info.cors.clone(),
				website: route_info.website,
				readonly: route_info.readonly.clone(),
				method_name: method_name.clone(),
				controller_class: controller_class.clone(),
				params,
				method_params: method_params.clone(),
				location: crate::model::TrackedMinLoc::from(MinLoc {
					path,
					range: span_conv(decorator_node.range()),
				}),
				module,
				overrides: parent_class.as_ref().map(|_| route_path.clone()),
				deleted: false,
			});
		}
	}

	trace!("index_controllers: found {} routes in {:?}", routes.len(), path);
	Ok(routes)
}

/// Parsed route decorator arguments.
struct ParsedRouteInfo {
	paths: Vec<ImStr>,
	route_type: controller::RouteType,
	auth: controller::AuthType,
	methods: Option<Vec<controller::HttpMethod>>,
	csrf: Option<bool>,
	cors: Option<ImStr>,
	website: bool,
	readonly: Option<controller::ReadonlyValue>,
}

impl Default for ParsedRouteInfo {
	fn default() -> Self {
		Self {
			paths: Vec::new(),
			route_type: controller::RouteType::Http,
			auth: controller::AuthType::User,
			methods: None,
			csrf: None,
			cors: None,
			website: false,
			readonly: None,
		}
	}
}

/// Parse route decorator arguments to extract path(s) and options.
fn parse_route_args(args_node: Node, contents: &[u8]) -> ParsedRouteInfo {
	use controller::{AuthType, HttpMethod, ReadonlyValue, RouteType};

	let mut info = ParsedRouteInfo::default();
	let mut cursor = args_node.walk();

	// Iterate through children of argument_list
	for child in args_node.named_children(&mut cursor) {
		match child.kind() {
			// First positional argument - route path(s)
			"string" => {
				// Single path
				let path_str = extract_string_content(child, contents);
				if !path_str.is_empty() && info.paths.is_empty() {
					info.paths.push(path_str.into());
				}
			}
			"list" => {
				// Multiple paths: ['/path1', '/path2']
				if info.paths.is_empty() {
					let mut list_cursor = child.walk();
					for item in child.named_children(&mut list_cursor) {
						if item.kind() == "string" {
							let path_str = extract_string_content(item, contents);
							if !path_str.is_empty() {
								info.paths.push(path_str.into());
							}
						}
					}
				}
			}
			"keyword_argument" => {
				// Extract keyword name and value
				if let Some(key_node) = child.child_by_field_name("name") {
					let key = String::from_utf8_lossy(&contents[key_node.byte_range()]);
					if let Some(value_node) = child.child_by_field_name("value") {
						match key.as_ref() {
							"type" => {
								let value = extract_string_content(value_node, contents);
								if let Ok(rt) = value.parse::<RouteType>() {
									info.route_type = rt;
								}
							}
							"auth" => {
								let value = extract_string_content(value_node, contents);
								if let Ok(at) = value.parse::<AuthType>() {
									info.auth = at;
								}
							}
							"methods" => {
								// methods=['GET', 'POST']
								if value_node.kind() == "list" {
									let mut methods = Vec::new();
									let mut list_cursor = value_node.walk();
									for item in value_node.named_children(&mut list_cursor) {
										if item.kind() == "string" {
											let method_str = extract_string_content(item, contents);
											if let Ok(method) = method_str.parse::<HttpMethod>() {
												methods.push(method);
											}
										}
									}
									if !methods.is_empty() {
										info.methods = Some(methods);
									}
								}
							}
							"csrf" => {
								info.csrf = Some(extract_bool_value(value_node, contents));
							}
							"cors" => {
								let value = extract_string_content(value_node, contents);
								if !value.is_empty() {
									info.cors = Some(value.into());
								}
							}
							"website" => {
								info.website = extract_bool_value(value_node, contents);
							}
							"readonly" => {
								// Can be True, False, or a callable (mark as Dynamic)
								match value_node.kind() {
									"true" | "false" => {
										info.readonly =
											Some(ReadonlyValue::Static(extract_bool_value(value_node, contents)));
									}
									_ => {
										// It's a callable or expression
										info.readonly = Some(ReadonlyValue::Dynamic);
									}
								}
							}
							_ => {} // Ignore other kwargs
						}
					}
				}
			}
			_ => {}
		}
	}

	// Default path if none specified (for inheritance override scenarios)
	if info.paths.is_empty() {
		// Route decorator without path - this is an override
		info.paths.push(ImStr::from(""));
	}

	info
}

/// Extract string content without quotes.
fn extract_string_content(node: Node, contents: &[u8]) -> String {
	if node.kind() != "string" {
		return String::new();
	}
	let text = String::from_utf8_lossy(&contents[node.byte_range()]);
	// Remove quotes (single, double, or triple)
	let text = text.trim();
	if text.starts_with("'''") || text.starts_with("\"\"\"") {
		text.strip_prefix("'''")
			.or_else(|| text.strip_prefix("\"\"\""))
			.and_then(|s| s.strip_suffix("'''").or_else(|| s.strip_suffix("\"\"\"")))
			.unwrap_or(text)
			.to_string()
	} else if text.starts_with('\'') || text.starts_with('"') {
		text.strip_prefix('\'')
			.or_else(|| text.strip_prefix('"'))
			.and_then(|s| s.strip_suffix('\'').or_else(|| s.strip_suffix('"')))
			.unwrap_or(text)
			.to_string()
	} else {
		text.to_string()
	}
}

/// Extract boolean value from a node.
fn extract_bool_value(node: Node, contents: &[u8]) -> bool {
	match node.kind() {
		"true" => true,
		"false" => false,
		_ => {
			// Check the text content
			let text = String::from_utf8_lossy(&contents[node.byte_range()]);
			text.trim() == "True"
		}
	}
}

/// Extract method parameters from a parameters node (excluding 'self').
fn extract_method_params(node: Node, contents: &[u8]) -> Vec<ImStr> {
	let mut params = Vec::new();
	let mut cursor = node.walk();

	for child in node.named_children(&mut cursor) {
		match child.kind() {
			"identifier" => {
				let name = String::from_utf8_lossy(&contents[child.byte_range()]);
				if name != "self" {
					params.push(ImStr::from(name.as_ref()));
				}
			}
			"default_parameter" | "typed_parameter" | "typed_default_parameter" => {
				// Get the name from the first child
				if let Some(name_node) = child.python_nth_named_child::<0>() {
					let name = String::from_utf8_lossy(&contents[name_node.byte_range()]);
					if name != "self" {
						params.push(ImStr::from(name.as_ref()));
					}
				}
			}
			"list_splat_pattern" | "dictionary_splat_pattern" => {
				// *args or **kwargs - get name without prefix
				if let Some(name_node) = child.python_nth_named_child::<0>() {
					let name = String::from_utf8_lossy(&contents[name_node.byte_range()]);
					params.push(ImStr::from(name.as_ref()));
				}
			}
			_ => {}
		}
	}

	params
}

#[cfg(test)]
mod tests {
	use crate::index::{_I, Index, Interner, ModelQuery, ModuleEntry};
	use crate::model::ModelType;
	use crate::utils::{acc_vec, python_parser};
	use pretty_assertions::assert_eq;
	use std::collections::HashMap;
	use std::path::{Path, PathBuf};
	use tree_sitter::{QueryCursor, StreamingIterator, StreamingIteratorMut};

	use super::{index_models, parse_manifest_info};

	#[test]
	fn test_interner_functionality() {
		let interner = Interner::default();

		// Test get_or_intern with strings
		let spur1 = interner.get_or_intern("test_string");
		let spur2 = interner.get_or_intern("test_string");
		assert_eq!(spur1, spur2, "Same string should return same Spur");

		let spur3 = interner.get_or_intern("different_string");
		assert_ne!(spur1, spur3, "Different strings should return different Spurs");

		// Test get_or_intern_path
		let path = Path::new("/test/path");
		let path_spur1 = interner.get_or_intern_path(path);
		let path_spur2 = interner.get_or_intern_path(path);
		assert_eq!(path_spur1, path_spur2, "Same path should return same Spur");

		// Test that path and string with same content return same Spur
		let string_spur = interner.get_or_intern("/test/path");
		assert_eq!(
			path_spur1, string_spur,
			"Path and equivalent string should return same Spur"
		);
	}

	#[test]
	fn test_find_module_of() {
		let index = Index::default();

		// Setup test data
		let root = PathBuf::from("/test/root");
		let mut modules = HashMap::new();

		let module_entry = ModuleEntry {
			path: "test_module".into(),
			dependencies: Box::new([]),
			auto_install: false,
			loaded: Default::default(),
			loaded_dependents: Default::default(),
		};
		modules.insert(_I("test_module").into(), module_entry);
		index.roots.insert(root.clone(), modules);

		// Test finding module
		let test_path = Path::new("/test/root/test_module/models/test.py");
		let found_module = index.find_module_of(test_path);
		assert!(found_module.is_some(), "Should find module for path within module");

		// Test path outside any module
		let outside_path = Path::new("/other/path/file.py");
		let not_found = index.find_module_of(outside_path);
		assert!(not_found.is_none(), "Should not find module for path outside roots");
	}

	#[test]
	fn test_find_root_of() {
		let index = Index::default();

		// Setup test data
		let root1 = PathBuf::from("/test/root1");
		let root2 = PathBuf::from("/test/root2");
		index.roots.insert(root1.clone(), HashMap::new());
		index.roots.insert(root2.clone(), HashMap::new());

		// Test finding root
		let test_path = Path::new("/test/root1/some/nested/path");
		let found_root = index.find_root_of(test_path);
		assert_eq!(found_root, Some(root1), "Should find correct root");

		// Test path not under any root
		let outside_path = Path::new("/other/path");
		let not_found = index.find_root_of(outside_path);
		assert!(not_found.is_none(), "Should not find root for path outside all roots");
	}

	#[test]
	fn test_find_root_from_module() {
		let index = Index::default();

		// Setup test data
		let root = PathBuf::from("/test/root");
		let mut modules = HashMap::new();
		let module_key = _I("test_module").into();

		let module_entry = ModuleEntry {
			path: "test_module".into(),
			dependencies: Box::new([]),
			auto_install: false,
			loaded: Default::default(),
			loaded_dependents: Default::default(),
		};
		modules.insert(module_key, module_entry);
		index.roots.insert(root.clone(), modules);

		// Test finding root from module
		let found_root = index.find_root_from_module(module_key);
		assert_eq!(found_root, Some(root), "Should find root containing the module");

		// Test non-existent module
		let non_existent = _I("non_existent").into();
		let not_found = index.find_root_from_module(non_existent);
		assert!(not_found.is_none(), "Should not find root for non-existent module");
	}

	#[test]
	fn test_resolve_py_module() {
		let index = Index::default();

		// Setup test data
		let root = PathBuf::from("/test/root");
		let mut modules = HashMap::new();
		let module_key = _I("test_module").into();

		let module_entry = ModuleEntry {
			path: "test_module".into(),
			dependencies: Box::new([]),
			auto_install: false,
			loaded: Default::default(),
			loaded_dependents: Default::default(),
		};
		modules.insert(module_key, module_entry);
		index.roots.insert(root, modules);

		// Test resolving odoo.addons.module_name pattern
		let module_path = "odoo.addons.test_module";
		let resolved = index.resolve_py_module(module_path);
		// Note: This will return None in test because the file doesn't actually exist
		// In a real scenario with actual files, this would resolve to the __init__.py path
		assert!(resolved.is_none(), "Should return None when file doesn't exist");

		// Test resolving with submodule
		let submodule_path = "odoo.addons.test_module.models.test";
		let resolved_sub = index.resolve_py_module(submodule_path);
		assert!(resolved_sub.is_none(), "Should return None when file doesn't exist");

		// Test invalid module path
		let invalid_path = "invalid.module.path";
		let not_resolved = index.resolve_py_module(invalid_path);
		assert!(not_resolved.is_none(), "Should not resolve invalid module path");
	}

	#[test]
	fn test_discover_dependents_of() {
		let index = Index::default();

		// Setup test data with dependencies: base -> module_a -> module_b
		let root = PathBuf::from("/test/root");
		let mut modules = HashMap::new();

		let base_key = _I("base").into();
		let module_a_key = _I("module_a").into();
		let module_b_key = _I("module_b").into();

		modules.insert(
			base_key,
			ModuleEntry {
				path: "base".into(),
				dependencies: Box::new([]),
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		modules.insert(
			module_a_key,
			ModuleEntry {
				path: "module_a".into(),
				dependencies: Box::new([base_key]),
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		modules.insert(
			module_b_key,
			ModuleEntry {
				path: "module_b".into(),
				dependencies: Box::new([module_a_key]),
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		index.roots.insert(root, modules);

		// Test discovering dependents of base (should find module_a and module_b)
		let base_dependents = index.discover_dependents_of(base_key);
		assert!(
			base_dependents.contains(&module_a_key),
			"base should have module_a as dependent"
		);
		assert!(
			base_dependents.contains(&module_b_key),
			"base should have module_b as transitive dependent"
		);

		// Test discovering dependents of module_a (should find module_b)
		let module_a_dependents = index.discover_dependents_of(module_a_key);
		assert!(
			module_a_dependents.contains(&module_b_key),
			"module_a should have module_b as dependent"
		);
		assert!(
			!module_a_dependents.contains(&base_key),
			"module_a should not have base as dependent"
		);

		// Test discovering dependents of module_b (should find none)
		let module_b_dependents = index.discover_dependents_of(module_b_key);
		assert!(module_b_dependents.is_empty(), "module_b should have no dependents");
	}

	#[test]
	fn test_discover_dependents_of_with_auto_install() {
		let index = Index::default();

		// Setup test data: sale and crm modules, plus sale_crm with auto_install
		let root = PathBuf::from("/test/root");
		let mut modules = HashMap::new();

		let sale_key = _I("sale").into();
		let crm_key = _I("crm").into();
		let sale_crm_key = _I("sale_crm").into();

		modules.insert(
			sale_key,
			ModuleEntry {
				path: "sale".into(),
				dependencies: Box::new([]),
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		modules.insert(
			crm_key,
			ModuleEntry {
				path: "crm".into(),
				dependencies: Box::new([]),
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		modules.insert(
			sale_crm_key,
			ModuleEntry {
				path: "sale_crm".into(),
				dependencies: Box::new([sale_key, crm_key]),
				auto_install: true,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		index.roots.insert(root, modules);

		// Test: sale should have sale_crm as dependent
		let sale_dependents = index.discover_dependents_of(sale_key);

		assert!(
			sale_dependents.contains(&sale_crm_key),
			"sale should have sale_crm as dependent due to auto_install, but got: {:?}",
			sale_dependents
		);

		// Test: crm should have sale_crm as dependent
		let crm_dependents = index.discover_dependents_of(crm_key);
		assert!(
			crm_dependents.contains(&sale_crm_key),
			"crm should have sale_crm as dependent due to auto_install, but got: {:?}",
			crm_dependents
		);
	}

	#[test]
	fn test_resolve_transitive_dependencies() {
		let index = Index::default();
		let root = PathBuf::from("/test/root");

		// Setup: A depends on B, B depends on C, C depends on base
		let a_key = _I("module_a").into();
		let b_key = _I("module_b").into();
		let c_key = _I("module_c").into();
		let base_key = _I("base").into();

		let mut modules = HashMap::new();

		modules.insert(
			base_key,
			ModuleEntry {
				path: "base".into(),
				dependencies: Box::new([]),
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		modules.insert(
			c_key,
			ModuleEntry {
				path: "module_c".into(),
				dependencies: Box::new([base_key]),
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		modules.insert(
			b_key,
			ModuleEntry {
				path: "module_b".into(),
				dependencies: Box::new([c_key]),
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		modules.insert(
			a_key,
			ModuleEntry {
				path: "module_a".into(),
				dependencies: Box::new([b_key]),
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		index.roots.insert(root.clone(), modules);

		// Test that resolving A returns all transitive dependencies
		let deps = index.resolve_transitive_dependencies(a_key);
		assert!(deps.contains(&a_key), "Should include the module itself");
		assert!(deps.contains(&b_key), "Should include direct dependency B");
		assert!(deps.contains(&c_key), "Should include transitive dependency C");
		assert!(deps.contains(&base_key), "Should include transitive dependency base");
		assert_eq!(deps.len(), 4, "Should have exactly 4 dependencies");
	}

	#[test]
	fn test_lacks_dependency() {
		let index = Index::default();
		let module = |path: &str, dependencies: Vec<_>| ModuleEntry {
			path: path.into(),
			dependencies: dependencies.into_boxed_slice(),
			auto_install: false,
			loaded: Default::default(),
			loaded_dependents: Default::default(),
		};

		let mine = _I("mine").into();
		let sale = _I("sale").into();
		let stock = _I("stock").into();

		let mut modules = HashMap::new();
		modules.insert(sale, module("sale", vec![]));
		modules.insert(stock, module("stock", vec![]));
		modules.insert(mine, module("mine", vec![sale]));
		index.roots.insert(PathBuf::from("/test/root"), modules);

		assert!(!index.lacks_dependency(mine, mine), "a module may reference itself");
		assert!(!index.lacks_dependency(mine, sale), "sale is declared");
		assert!(index.lacks_dependency(mine, stock), "stock is reachable but undeclared");
	}

	#[test]
	fn test_lacks_dependency_stays_silent_when_graph_is_incomplete() {
		let index = Index::default();
		let mine = _I("mine").into();
		let unindexed = _I("unindexed").into();
		let stock = _I("stock").into();

		let mut modules = HashMap::new();
		modules.insert(
			mine,
			ModuleEntry {
				path: "mine".into(),
				dependencies: Box::new([unindexed]),
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);
		index.roots.insert(PathBuf::from("/test/root"), modules);

		assert!(!index.lacks_dependency(mine, stock));
	}

	#[test]
	fn test_circular_dependency_handling() {
		let index = Index::default();
		let root = PathBuf::from("/test/root");

		// Setup: A depends on B, B depends on C, C depends on A (circular)
		let a_key = _I("module_a").into();
		let b_key = _I("module_b").into();
		let c_key = _I("module_c").into();
		let base_key = _I("base").into();

		let mut modules = HashMap::new();

		modules.insert(
			base_key,
			ModuleEntry {
				path: "base".into(),
				dependencies: Box::new([]),
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		modules.insert(
			a_key,
			ModuleEntry {
				path: "module_a".into(),
				dependencies: Box::new([b_key, base_key]),
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		modules.insert(
			b_key,
			ModuleEntry {
				path: "module_b".into(),
				dependencies: Box::new([c_key, base_key]),
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		modules.insert(
			c_key,
			ModuleEntry {
				path: "module_c".into(),
				dependencies: Box::new([a_key, base_key]), // Circular dependency back to A
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		index.roots.insert(root.clone(), modules);

		// Test that circular dependencies don't cause infinite loop
		let deps = index.resolve_transitive_dependencies(a_key);
		assert!(deps.contains(&a_key), "Should include module A");
		assert!(deps.contains(&b_key), "Should include module B");
		assert!(deps.contains(&c_key), "Should include module C");
		assert!(deps.contains(&base_key), "Should include base");
		assert_eq!(deps.len(), 4, "Should handle circular deps correctly");
	}

	#[test]
	fn test_get_all_available_modules() {
		let index = Index::default();
		let root1 = PathBuf::from("/test/root1");
		let root2 = PathBuf::from("/test/root2");

		let mut modules1 = HashMap::new();
		let mut modules2 = HashMap::new();

		let base_key = _I("base").into();
		let sale_key = _I("sale").into();
		let stock_key = _I("stock").into();

		modules1.insert(
			base_key,
			ModuleEntry {
				path: "base".into(),
				dependencies: Box::new([]),
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		modules1.insert(
			sale_key,
			ModuleEntry {
				path: "sale".into(),
				dependencies: Box::new([base_key]),
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		modules2.insert(
			stock_key,
			ModuleEntry {
				path: "stock".into(),
				dependencies: Box::new([base_key]),
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		index.roots.insert(root1, modules1);
		index.roots.insert(root2, modules2);

		// Test that we get all modules from all roots
		let all_modules = index.get_all_available_modules();
		assert!(all_modules.contains(&base_key), "Should include base");
		assert!(all_modules.contains(&sale_key), "Should include sale");
		assert!(all_modules.contains(&stock_key), "Should include stock");
		assert_eq!(all_modules.len(), 3, "Should have exactly 3 modules");
	}

	#[test]
	fn test_implicit_base_dependency() {
		let index = Index::default();
		let root = PathBuf::from("/test/root");

		// Test that non-base modules get base as implicit dependency
		let sale_key = _I("sale").into();
		let product_key = _I("product").into();
		let base_key = _I("base").into();

		let mut modules = HashMap::new();

		// Add base module first
		modules.insert(
			base_key,
			ModuleEntry {
				path: "base".into(),
				dependencies: Box::new([]),
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		// Add sale module with only product as explicit dependency
		// This should get base added implicitly
		modules.insert(
			sale_key,
			ModuleEntry {
				path: "sale".into(),
				dependencies: Box::new([product_key]),
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		// Add product module with no dependencies
		// This should get base added implicitly
		modules.insert(
			product_key,
			ModuleEntry {
				path: "product".into(),
				dependencies: Box::new([]),
				auto_install: false,
				loaded: Default::default(),
				loaded_dependents: Default::default(),
			},
		);

		index.roots.insert(root.clone(), modules);

		// Process implicit base dependencies
		index.add_implicit_base_dependencies();

		let modules = index.roots.get(&root).unwrap();
		let sale_entry = modules.get(&sale_key).unwrap();
		assert!(
			sale_entry.dependencies.contains(&product_key),
			"sale should have product as dependency"
		);
		assert!(
			sale_entry.dependencies.contains(&base_key),
			"sale should have base as implicit dependency"
		);

		// Test that base module doesn't get base as dependency
		let base_entry = modules.get(&base_key).unwrap();
		assert!(
			!base_entry.dependencies.contains(&base_key),
			"base should not have itself as dependency"
		);

		// Test that product gets base as implicit dependency
		let product_entry = modules.get(&product_key).unwrap();
		assert!(
			product_entry.dependencies.contains(&base_key),
			"product should have base as implicit dependency"
		);
	}

	#[test]
	fn test_delete_marked_entries() {
		let index = Index::default();

		// Add some test models
		let root = _I("/test");
		let path = crate::index::PathSymbol::strip_root(root, Path::new("/test/path"));
		let models = vec![crate::model::Model {
			type_: ModelType::Base {
				name: "test_model".into(),
				ancestors: vec![],
			},
			range: Default::default(),
			byte_range: Default::default(),
			base_type: Default::default(),
		}];
		index.models.append(path, false, &models);

		// Mark an entry for deletion
		if let Some(mut entry) = index.models.iter_mut().next() {
			entry.deleted = true;
		}

		let count_before = index.models.len();
		index.delete_marked_entries();
		let count_after = index.models.len();

		assert!(count_after < count_before, "Should have fewer entries after deletion");
	}

	#[test]
	fn test_parse_manifest() {
		use crate::test_utils;

		// Setup test manifest content
		let manifest_content = br#"
{
    'name': 'Test Module',
    'depends': ['base', 'web', 'mail'],
    'version': '1.0',
}
"#;

		let manifest_path = PathBuf::from("/test/module/__manifest__.py");

		// Mock the file system
		if let Ok(mut fs) = test_utils::fs::TEST_FS.write() {
			fs.insert(manifest_path.clone(), manifest_content);
		}

		let manifest_info = parse_manifest_info(&manifest_path).unwrap();

		// Should include 'base' (auto-added) plus the dependencies from the manifest
		assert!(
			manifest_info.dependencies.len() >= 3,
			"Should have at least base, web, and mail dependencies"
		);

		// Check that base is included (it's auto-added for non-base modules)
		let base_key = _I("base").into();
		assert!(
			manifest_info.dependencies.contains(&base_key),
			"Should include base dependency"
		);

		// Check auto_install is false by default
		assert!(!manifest_info.auto_install, "auto_install should be false by default");
	}

	#[test]
	fn test_parse_manifest_with_auto_install() {
		use crate::test_utils;

		// Setup test manifest content with auto_install
		let manifest_content = br#"
{
    'name': 'Test Auto Install Module',
    'depends': ['base', 'web'],
    'auto_install': True,
}
"#;

		let manifest_path = PathBuf::from("/test/auto_module/__manifest__.py");

		// Mock the file system
		if let Ok(mut fs) = test_utils::fs::TEST_FS.write() {
			fs.insert(manifest_path.clone(), manifest_content);
		}

		let manifest_info = parse_manifest_info(&manifest_path).unwrap();

		assert!(
			manifest_info.dependencies.len() >= 2,
			"Should have at least base and web dependencies"
		);

		assert!(manifest_info.auto_install, "auto_install should be true");
	}

	#[test]
	fn test_model_query() {
		let mut parser = python_parser();
		let contents = br#"
class Foo(models.AbstractModel):
	_name = 'foo'
	_inherit = ['foo', 'bar']
	@api.depends('foo')
	def foo(self):
		pass

class Bar(models.Model):
	def _default_stuff(): pass
	_name = 'bar'
	what = fields.Foo()
	_inherit = 'baz'

class Base(models.Model):
	_name = 'haha'
	_description = 'What?'
	_order = 'foo, bar'

"#;
		let ast = parser.parse(&contents[..], None).unwrap();
		let query = ModelQuery::query();
		let mut cursor = QueryCursor::new();
		let expected: &[&[&str]] = &[
			&["models", "AbstractModel", "_name"],
			&["models", "AbstractModel", "_inherit"],
			&["models", "Model", "_name"],
			&["models", "Model", "_inherit"],
			&["models", "Model", "_name"],
		];
		let actual = cursor
			.matches(query, ast.root_node(), &contents[..])
			.map(|match_| {
				match_
					.captures
					.iter()
					.skip(1)
					.map(|capture| String::from_utf8_lossy(&contents[capture.node.byte_range()]))
					.collect::<Vec<_>>()
			})
			.fold_mut(vec![], acc_vec);
		assert_eq!(expected, actual);
	}

	#[test]
	fn test_index_query() {
		let models = index_models(
			r#"
class TransifexCodeTranslation(models.Model):
    _name = "transifex.code.translation"
    _description = "Code Translation"
    _log_access = False
"#,
		)
		.unwrap();
		assert!(matches!(
			&models[..],
			[super::Model {
				type_: super::ModelType::Base { .. },
				..
			}]
		));
	}

	#[test]
	fn test_index_config_parameters() {
		let (_, config_parameters) = super::index_models_with_config_parameters(
			r#"
class ResConfigSettings(models.TransientModel):
    _inherit = "res.config.settings"

    module_foo = fields.Boolean(config_parameter='foo.from_kwarg')

    def frobnicate(self):
        self.env['ir.config_parameter'].sudo().set_param('foo.from_set_param', '1')
        self.env['ir.config_parameter'].set_param(f'foo.{dynamic}', '1')
        key = 'foo.variable'
        self.env['ir.config_parameter'].set_param(key, '1')
"#,
		)
		.unwrap();
		let mut keys = config_parameters
			.iter()
			.map(|(key, _)| key.as_str())
			.collect::<Vec<_>>();
		keys.sort();
		// f-strings and non-literal keys are not indexed
		assert_eq!(keys, ["foo.from_kwarg", "foo.from_set_param"]);
	}

	#[test]
	fn test_depends_manifest_parsing() {
		use crate::test_utils;

		if let Ok(mut fs) = test_utils::fs::TEST_FS.write() {
			fs.insert(
				"foobar/__manifest__.py".into(),
				r#"{
    "name": "foobar",
    "depends": [
        "foo",
        # test dependencies
        "bar",  # this was not recognized
        # "skip",
    ],
}
"#
				.as_bytes(),
			);
		}

		let manifest_path = std::path::Path::new("foobar/__manifest__.py");
		let result = parse_manifest_info(manifest_path);

		match result {
			Ok(manifest_info) => {
				let deps = &manifest_info.dependencies;
				println!("Dependencies found: {} total", deps.len());
				for (i, dep) in deps.iter().enumerate() {
					println!("  {}. {:?}", i + 1, dep);
				}

				assert_eq!(
					deps.len(),
					2,
					"Expected to find 2 dependencies (foo + bar), but found {}",
					deps.len()
				);

				let dep_names: Vec<String> = deps.iter().map(|d| format!("{d:?}")).collect();
				assert!(
					dep_names.contains(&"Symbol<ModuleEntry>(\"foo\")".to_string()),
					"Expected to find 'foo' dependency"
				);
				assert!(
					dep_names.contains(&"Symbol<ModuleEntry>(\"bar\")".to_string()),
					"Expected to find 'bar' dependency (should now be recognized despite comment)"
				);
			}
			Err(e) => {
				panic!("Parsing should succeed but with incomplete results, got error: {e}");
			}
		}
	}

	#[test]
	fn test_index_functions() {
		use super::ModuleFunction;
		use tree_sitter::{QueryCursor, StreamingIterator};

		let code = br#"
def helper_returns_string():
    return "hello"

def helper_returns_int():
    return 42

class SomeModel:
    def method_inside_class(self):
        pass

def helper_with_decorator():
    pass
"#;

		// Debug: check the query
		let query = ModuleFunction::query();
		println!("Query pattern count: {}", query.pattern_count());
		println!("Query capture names: {:?}", query.capture_names());

		// Parse and print the tree
		let mut parser = python_parser();
		let ast = parser.parse(code, None).unwrap();

		println!("AST root: {:?}", ast.root_node());
		println!("AST root kind: {}", ast.root_node().kind());

		// Manual query test
		let mut cursor = QueryCursor::new();
		let mut matches = cursor.matches(query, ast.root_node(), &code[..]);
		let mut match_count = 0;
		while let Some(m) = matches.next() {
			match_count += 1;
			println!("Match {} with {} captures", match_count, m.captures.len());
			for cap in m.captures {
				let text = String::from_utf8_lossy(&code[cap.node.byte_range()]);
				println!("  Capture {}: {} -> '{}'", cap.index, cap.node.kind(), text);
			}
		}
		println!("Total matches: {}", match_count);

		// Now test index_functions
		use super::{PathSymbol, index_functions};
		let path = PathSymbol::empty();
		let functions = index_functions(code, path).unwrap();

		println!("Found {} functions", functions.len());
		for f in &functions {
			println!("  Function: '{}'", f.name);
		}

		assert_eq!(functions.len(), 3, "Should find 3 module-level functions");
		assert_eq!(<_ as AsRef<str>>::as_ref(&functions[0].name), "helper_returns_string");
		assert_eq!(<_ as AsRef<str>>::as_ref(&functions[1].name), "helper_returns_int");
		assert_eq!(<_ as AsRef<str>>::as_ref(&functions[2].name), "helper_with_decorator");
	}

	#[test]
	fn test_route_query_no_false_positives() {
		use tree_sitter::{QueryCursor, StreamingIterator};

		// This code has decorators that are NOT @http.route or @route
		// The RouteQuery should NOT match any of these
		let code = br#"
class Foo(Model):
    _name = "foo"

    bar = fields.Char()

    @api.depends("foo_id")
    def handler(self):
        pass
    
    @api.onchange("bar")
    def on_bar_change(self):
        pass
"#;

		let query = super::RouteQuery::query();
		println!("RouteQuery pattern count: {}", query.pattern_count());
		println!("RouteQuery capture names: {:?}", query.capture_names());

		let mut parser = python_parser();
		let ast = parser.parse(code, None).unwrap();

		let mut cursor = QueryCursor::new();
		let mut matches = cursor.matches(query, ast.root_node(), &code[..]);
		let mut match_count = 0;
		while let Some(m) = matches.next() {
			match_count += 1;
			if !m.captures.is_empty() {
				println!(
					"Unexpected match {} with {} captures (pattern {}):",
					match_count,
					m.captures.len(),
					m.pattern_index
				);
				for cap in m.captures {
					let text = String::from_utf8_lossy(&code[cap.node.byte_range()]);
					println!("  Capture {}: {} -> '{}'", cap.index, cap.node.kind(), text);
				}
			}
		}
		println!("RouteQuery found {} matches", match_count);

		// Should match 0 (no @http.route or @route in the code)
		assert_eq!(
			match_count, 0,
			"RouteQuery should not match @api.depends or other non-route decorators"
		);
	}

	#[test]
	fn test_route_query_matches_http_route() {
		use tree_sitter::QueryCursor;

		// This code has @http.route decorators that SHOULD match
		let code = br#"
class MyController(http.Controller):
    @http.route('/my/path', auth='public', type='http')
    def my_handler(self, **kw):
        pass
"#;

		let query = super::RouteQuery::query();
		let mut parser = python_parser();
		let ast = parser.parse(code, None).unwrap();

		let mut cursor = QueryCursor::new();
		let mut matches = cursor.matches(query, ast.root_node(), &code[..]);
		let mut match_count = 0;
		while let Some(m) = matches.next() {
			match_count += 1;
			println!("Match {} with {} captures:", match_count, m.captures.len());
			for cap in m.captures {
				let text = String::from_utf8_lossy(&code[cap.node.byte_range()]);
				println!("  Capture {}: {} -> '{}'", cap.index, cap.node.kind(), text);
			}
		}

		assert_eq!(match_count, 1, "RouteQuery should match @http.route decorator");
	}

	/// A module is marked `loaded` as soon as a `load_module` call claims it, well before it is
	/// indexed. Concurrent calls depending on it must wait for the indexing to finish instead of
	/// treating the claim as "ready".
	#[tokio::test]
	async fn test_wait_for_modules_being_indexed() {
		use std::sync::Arc;
		use std::time::Duration;

		let index = Arc::new(Index::default());
		let module: super::ModuleName = _I("claimed_but_not_indexed").into();

		// nothing in flight: returns immediately
		tokio::time::timeout(Duration::from_secs(1), index.wait_for_modules(&[module]))
			.await
			.expect("no module is being indexed");

		index.loading_modules.insert(module, ());
		let waiter = tokio::spawn({
			let index = Arc::clone(&index);
			async move { index.wait_for_modules(&[module]).await }
		});
		tokio::time::sleep(Duration::from_millis(50)).await;
		assert!(
			!waiter.is_finished(),
			"must wait while the module is still being indexed"
		);

		index.loading_modules.remove(&module);
		index.modules_indexed.notify_waiters();
		tokio::time::timeout(Duration::from_secs(1), waiter)
			.await
			.expect("must wake up once indexing is done")
			.unwrap();
	}

	/// Regression test for a reentrant `DashMap` deadlock in
	/// [`Index::delete_marked_entries`].
	///
	/// The buggy version held `models.iter_mut()`'s shard write-lock while calling
	/// `models.contains_key(..)` (a shard read-lock) inside the ancestor-retain
	/// closure. With only 4 shards, an ancestor key on the shard currently being
	/// iterated caused a read-vs-write deadlock on a single thread. Here every model
	/// lists every model (itself included) as an ancestor, so the first
	/// `contains_key` targets the shard the iterator already write-locks — a
	/// guaranteed hang on the old code. The worker runs on a separate thread with a
	/// watchdog so a regression fails loudly instead of wedging the whole suite.
	#[test]
	fn delete_marked_entries_does_not_deadlock() {
		use crate::model::{ModelEntry, ModelName};
		use std::sync::Arc;
		use std::sync::mpsc;
		use std::time::Duration;

		let index = Index::default();

		let names: Vec<ModelName> = (0..8)
			.map(|i| ModelName::from(_I(format!("test.deadlock.model_{i}"))))
			.collect();

		// Every model keeps ALL names (itself included) as ancestors and is not
		// deleted, forcing the ancestor-retain pass that re-locks the map.
		for &name in &names {
			index.models.insert(
				name,
				ModelEntry {
					ancestors: names.clone(),
					deleted: false,
					..Default::default()
				},
			);
		}

		let index = Arc::new(index);
		let worker = index.clone();
		let (tx, rx) = mpsc::channel();
		std::thread::spawn(move || {
			worker.delete_marked_entries();
			let _ = tx.send(());
		});

		match rx.recv_timeout(Duration::from_secs(10)) {
			Ok(()) => {
				// Nothing was deleted, so every model's ancestors survive intact.
				for &name in &names {
					let entry = index.models.get(&name).expect("model should still be present");
					assert_eq!(entry.ancestors.len(), names.len(), "live ancestors must be retained");
				}
			}
			Err(mpsc::RecvTimeoutError::Timeout) => {
				// The worker is wedged on the reentrant shard lock and will never
				// finish; leaving it detached is fine — the process exits at suite end.
				panic!("delete_marked_entries deadlocked (reentrant DashMap lock)");
			}
			Err(e) => panic!("worker channel error: {e}"),
		}
	}
}

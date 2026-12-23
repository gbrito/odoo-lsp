//! Uses of fields, methods and XML ids across the loaded modules, for `textDocument/references`.
//!
//! Nothing indexes uses ahead of time: a request reads the sources of the modules that can see
//! the symbol, skips files that do not mention it, and only parses (and for Python, type-checks)
//! the rest.

use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;

use rayon::prelude::*;
use tower_lsp_server::ls_types::{CallHierarchyIncomingCall, CallHierarchyItem, Location, SymbolKind};

use crate::backend::{Backend, CallHierarchyData};
use crate::call_graph::CallableId;
use crate::index::{ModuleName, RecordId};
use crate::model::{BASE_MODEL, ModelName};
use crate::prelude::*;
use crate::uses::{in_comment, reads_as_name};

use super::{PyCompletions, ThisModel, top_level_stmt};

impl Backend {
	/// The definitions and uses of the field or method `prop` of `model`.
	///
	/// A use is an attribute access on a value of `model` (or of a model related to it by
	/// inheritance), or a string naming it wherever go-to-definition resolves one: `mapped()` and
	/// friends, domains, `@api.depends` paths, `compute=`, `related=`, `create`/`write` values.
	pub fn property_references(&self, path: &Path, model: &str, prop: &str) -> anyhow::Result<Option<Vec<Location>>> {
		let model_key: ModelName = some!(_G(model)).into();
		let mut locations = some!(self.property_definitions(model_key, prop));
		let mut uses = (self.property_uses(model_key, prop, &Search::default()).0.into_iter())
			.filter(|use_| use_.belongs == Belongs::Symbol)
			.map(|use_| use_.location)
			.filter(|use_| !(locations.iter()).any(|definition| defines(definition, use_)))
			.collect::<Vec<_>>();
		sort_locations(&mut uses);
		uses.dedup();
		locations.extend(uses);
		locations.truncate(self.references_limit(path));
		Ok(Some(locations))
	}

	/// Where the field or method `prop` of `model` is defined.
	pub(crate) fn property_definitions(&self, model: ModelName, prop: &str) -> Option<Vec<Location>> {
		let entry = self.index.models.populate_properties(model, &[])?;
		let field = (entry.fields.as_ref())
			.and_then(|fields| fields.get(&_G(prop)?))
			.map(|field| vec![field.location.deref().clone().into()]);
		let method = (entry.methods.as_ref())
			.and_then(|methods| methods.get(&_G(prop)?))
			.map(|method| method.locations.iter().map(|loc| loc.deref().clone().into()).collect());
		field.or(method)
	}

	/// The methods and functions calling the method `method` of `model`, for
	/// `callHierarchy/incomingCalls`.
	pub fn method_incoming_calls(&self, model: &str, method: &str) -> Option<Vec<CallHierarchyIncomingCall>> {
		let model_key: ModelName = _G(model)?.into();
		let mut calls: Vec<CallHierarchyIncomingCall> = vec![];
		for use_ in self.property_uses(model_key, method, &Search::default()).0 {
			let Some(caller) = use_.caller.filter(|_| use_.belongs == Belongs::Symbol) else {
				continue;
			};
			let range = use_.location.range;
			match calls.iter_mut().find(|call| call.from == caller) {
				Some(call) => call.from_ranges.push(range),
				None => calls.push(CallHierarchyIncomingCall {
					from: caller,
					from_ranges: vec![range],
				}),
			}
		}
		Some(calls)
	}

	/// Every use of `prop` of `model` in the files that can see `model`, and in the folders of
	/// `search` every other place holding that name. Also how many files were not read in time.
	pub(crate) fn property_uses(&self, model: ModelName, prop: &str, search: &Search) -> (Vec<PropertyUse>, usize) {
		let owners = self.property_owners(model, prop);
		let family = (owners.iter())
			.flat_map(|&owner| self.model_family(owner))
			.collect::<HashSet<_>>();
		let files = self.files_seeing(&owners, search);
		search.scan(&files, |file| {
			let Some(contents) = self.source_text(file) else {
				return vec![];
			};
			if !contents.contains(prop) {
				return vec![];
			}
			let mut uses = match file.extension().and_then(|ext| ext.to_str()) {
				Some("py") => self.property_uses_in(file, &contents, &family, prop),
				Some("xml") => self.xml_property_uses_in(file, &contents, &family, prop),
				Some("csv") => self.csv_property_uses_in(file, &contents, &family, prop),
				_ => names_outside_comments(file, &contents, prop),
			};
			if !search.covers(file) {
				uses.retain(|use_| use_.belongs == Belongs::Symbol);
			}
			uses
		})
	}

	/// The columns of a data file named after its model.
	fn csv_property_uses_in(
		&self,
		file: &Path,
		contents: &str,
		family: &HashSet<ModelName>,
		prop: &str,
	) -> Vec<PropertyUse> {
		let header = contents.lines().next().unwrap_or_default();
		let model = (file.file_stem().and_then(|stem| _G(stem.to_str()?))).map(ModelName::from);
		let mut uses = names_outside_comments(file, header, prop);
		for use_ in &mut uses {
			use_.belongs = self.belongs(model, family, prop);
		}
		uses
	}

	/// Whose `prop` it is that is used on a value of `model`.
	pub(crate) fn belongs(&self, model: Option<ModelName>, family: &HashSet<ModelName>, prop: &str) -> Belongs {
		match model {
			Some(model) if family.contains(&model) => Belongs::Symbol,
			// a model without one says that its type was not inferred right
			Some(model) if self.has_property(model, prop) => Belongs::Model(model),
			_ => Belongs::Unknown,
		}
	}

	/// Whether a class of `model` itself defines `prop`, rather than one it inherits from.
	fn declares_property(&self, model: ModelName, prop: &str) -> bool {
		let classes = match self.index.models.get(&model) {
			Some(entry) => (entry.base.iter().chain(&entry.descendants))
				.map(|class| class.0.clone())
				.collect::<Vec<_>>(),
			None => return false,
		};
		let definitions = self.property_definitions(model, prop).unwrap_or_default();
		(classes.into_iter()).map(Location::from).any(|class| {
			(definitions.iter()).any(|it| {
				it.uri == class.uri && class.range.start <= it.range.start && it.range.start <= class.range.end
			})
		})
	}

	fn has_property(&self, model: ModelName, prop: &str) -> bool {
		let Some(prop) = _G(prop) else { return false };
		(self.index.models.populate_properties(model, &[])).is_some_and(|entry| {
			(entry.fields.as_ref()).is_some_and(|fields| fields.contains_key(&prop))
				|| (entry.methods.as_ref()).is_some_and(|methods| methods.contains_key(&prop))
		})
	}

	/// The files that can refer to what one of `owners` has, those of [`Search::first`] first.
	pub(crate) fn files_seeing(&self, owners: &[ModelName], search: &Search) -> Vec<PathBuf> {
		let modules = (owners.iter())
			.map(|&owner| self.module_of_model(owner))
			.collect::<HashSet<_>>();
		let mut files = (search.files().into_iter())
			.filter(|file| {
				let Some(module) = self.index.find_module_of(file) else {
					return true;
				};
				(modules.iter()).any(|owner| owner.is_none_or(|owner| self.sees(module, owner)))
			})
			.collect::<Vec<_>>();
		let mut seen = files.iter().cloned().collect::<HashSet<_>>();
		for module in modules {
			for file in self.sources_seeing(module, &["py", "xml"]) {
				if !seen.contains(&file) {
					seen.insert(file.clone());
					files.push(file);
				}
			}
		}
		files
	}

	/// Whether `module` is, or depends on, `other`.
	fn sees(&self, module: ModuleName, other: ModuleName) -> bool {
		module == other || self.index.resolve_transitive_dependencies(module).contains(&other)
	}

	/// Uses of `prop` on one of `family` in a Python file, and its other places in the file.
	fn property_uses_in(
		&self,
		file: &Path,
		contents: &str,
		family: &HashSet<ModelName>,
		prop: &str,
	) -> Vec<PropertyUse> {
		let Ok(ast) = crate::index::parse_python(contents) else {
			return vec![];
		};
		let Some(uri) = Uri::from_file_path(file) else {
			return vec![];
		};
		let root = ast.root_node();
		let rope = Rope::from_str(contents);
		let location = |range: core::ops::Range<usize>| Location {
			uri: uri.clone(),
			range: rope_conv(range.map_unit(ByteOffset), rope.slice(..)),
		};
		let current_path = self.index.path_symbol(file);
		let mut uses = vec![];
		let mut seen = HashSet::new();

		// self.prop, record.prop()
		for node in PreTravel::new(root) {
			if node.kind() != "attribute" {
				continue;
			}
			let (Some(object), Some(attribute)) = (
				node.child_by_field_name("object"),
				node.child_by_field_name("attribute"),
			) else {
				continue;
			};
			if &contents[attribute.byte_range()] != prop {
				continue;
			}
			let Some(top) = top_level_stmt(root, object.end_byte()) else {
				continue;
			};
			let model =
				(self.index).model_of_range(top, object.byte_range().map_unit(ByteOffset), contents, current_path);
			seen.insert(attribute.start_byte());
			let called = (node.parent())
				.is_some_and(|call| call.kind() == "call" && call.child_by_field_name("function") == Some(node));
			uses.push(PropertyUse {
				location: location(attribute.byte_range()),
				caller: called.then(|| caller_of(node, &uri, file, contents, &rope)).flatten(),
				belongs: self.belongs(model, family, prop),
			});
		}

		// strings naming it, resolved like go-to-definition
		let query = PyCompletions::query();
		let mut cursor = tree_sitter::QueryCursor::new();
		let mut this_model = ThisModel::default();
		let mut matches = cursor.matches(query, root, contents.as_bytes());
		while let Some(match_) = matches.next() {
			for capture in match_.captures {
				let scope = match PyCompletions::from(capture.index) {
					Some(PyCompletions::Model) => {
						let is_prop = (match_.nodes_for_capture_index(PyCompletions::Prop as _).next())
							.is_some_and(|prop| matches!(&contents[prop.byte_range()], "_name" | "_inherit"));
						if is_prop && let Some(top) = top_level_stmt(root, capture.node.end_byte()) {
							this_model.tag_model(capture.node, match_, top.byte_range(), contents);
						}
						continue;
					}
					// the string, and the commands of `{"line_ids": [Command.create({..})]}`
					Some(PyCompletions::Mapped) => match capture.node.python_next_named_sibling() {
						Some(cmdlist) if cmdlist.parent().is_some_and(|parent| parent.kind() == "pair") => {
							capture.node.start_byte()..cmdlist.end_byte()
						}
						_ => capture.node.byte_range(),
					},
					Some(PyCompletions::FieldDescriptor) => {
						let Some(value) = python_next_named_sibling(capture.node) else {
							continue;
						};
						value.byte_range()
					}
					_ => continue,
				};
				let names = names_in(contents, scope, prop);
				// `unknown.write({"prop": ..})` is taken for one of this model, which helps
				// completion but is only a guess
				let guessed = !names.is_empty()
					&& (match_.nodes_for_capture_index(PyCompletions::MappedTarget as _).next()).is_some_and(
						|target| {
							let range = target.byte_range().map_unit(ByteOffset);
							(top_level_stmt(root, target.end_byte()))
								.and_then(|top| self.index.model_of_range(top, range, contents, current_path))
								.is_none()
						},
					);
				if guessed {
					continue;
				}
				for start in names {
					if seen.contains(&start) {
						continue;
					}
					let Some((needle, model)) =
						self.property_at(current_path, root, match_, capture, start, this_model.inner, contents)
					else {
						continue;
					};
					let belongs = self.belongs(Some(model.into()), family, prop);
					if needle == prop && belongs != Belongs::Unknown {
						seen.insert(start);
						uses.push(PropertyUse {
							location: location(start..start + prop.len()),
							caller: None,
							belongs,
						});
					}
				}
			}
		}

		for start in names_in(contents, 0..contents.len(), prop) {
			if seen.contains(&start) {
				continue;
			}
			let belongs = match name_in_python(root, contents, start, prop) {
				PythonName::Nothing => continue,
				PythonName::Unknown => Belongs::Unknown,
				PythonName::DefinedOn(models) => (models.iter())
					.map(|model| self.belongs(_G(model).map(Into::into), family, prop))
					.max_by_key(|belongs| *belongs == Belongs::Symbol)
					.unwrap_or(Belongs::Unknown),
			};
			uses.push(PropertyUse {
				location: location(start..start + prop.len()),
				caller: None,
				belongs,
			});
		}
		uses
	}

	/// The field or method whose name is at `offset` where it is defined, in `root`, a top-level
	/// statement: `def prop(..)` or `prop = fields.X(..)` in the class of a model.
	pub(super) fn property_defined_at<'a>(
		&self,
		offset: usize,
		root: Node<'_>,
		contents: &'a str,
	) -> Option<(String, &'a str)> {
		let name = root.descendant_for_byte_range(offset, offset)?;
		if name.kind() != "identifier" {
			return None;
		}
		let parent = name.parent()?;
		let defines = match parent.kind() {
			"function_definition" => parent.child_by_field_name("name") == Some(name),
			"assignment" => parent.child_by_field_name("left") == Some(name),
			_ => false,
		};
		if !defines {
			return None;
		}
		let model = class_models(enclosing_class(name)?, contents).into_iter().next()?;
		Some((model.to_string(), &contents[name.byte_range()]))
	}

	/// The module defining `model` (with `_name`), if known.
	pub(crate) fn module_of_model(&self, model: ModelName) -> Option<ModuleName> {
		let path = self.index.models.get(&model)?.base.as_ref()?.0.path.to_path();
		self.index.find_module_of(&path)
	}

	/// `model` and the models it inherits from, directly or not, that have `prop` too: the same
	/// field or method is reached through each of them and the models inheriting from them.
	///
	/// Only `model` itself if it declares its own: what a sibling is used with does not reach that.
	/// So too for what every model has from `base`, like `write`.
	pub(crate) fn property_owners(&self, model: ModelName, prop: &str) -> Vec<ModelName> {
		let mut owners = vec![model];
		if self.has_property(_I(BASE_MODEL).into(), prop) || self.declares_property(model, prop) {
			return owners;
		}
		let mut queue = vec![model];
		let mut seen = HashSet::from([model]);
		while let Some(current) = queue.pop() {
			let ancestors = (self.index.models.get(&current))
				.map(|entry| entry.ancestors.clone())
				.unwrap_or_default();
			for ancestor in ancestors {
				if !seen.insert(ancestor) {
					continue;
				}
				queue.push(ancestor);
				if self.has_property(ancestor, prop) {
					owners.push(ancestor);
				}
			}
		}
		owners
	}

	/// `model`, the models it inherits from and the models inheriting from it, directly or not: a
	/// field or method of one can be reached through any of them.
	fn model_family(&self, model: ModelName) -> HashSet<ModelName> {
		let parents = (self.index.models.iter())
			.map(|entry| (*entry.key(), entry.ancestors.clone()))
			.collect::<HashMap<_, _>>();
		let mut children = HashMap::<ModelName, Vec<ModelName>>::new();
		for (&child, ancestors) in &parents {
			for &ancestor in ancestors {
				children.entry(ancestor).or_default().push(child);
			}
		}
		let mut family = HashSet::from([model]);
		for relatives in [&parents, &children] {
			let mut seen = HashSet::from([model]);
			let mut queue = vec![model];
			while let Some(current) = queue.pop() {
				for &relative in relatives.get(&current).into_iter().flatten() {
					if seen.insert(relative) {
						queue.push(relative);
					}
				}
			}
			family.extend(seen);
		}
		family
	}

	/// The definition and uses of the XML id `xml_id` (unqualified ids are taken as ids of
	/// `current_module`): `ref=`, `inherit_id`, `parent=`, `action=`, `groups=`, `ref('..')` and
	/// `%(..)d` in XML, `env.ref("..")` and friends in Python, columns of CSV files.
	pub fn xml_id_references(
		&self,
		path: &Path,
		xml_id: &str,
		current_module: Option<ModuleName>,
	) -> anyhow::Result<Option<Vec<Location>>> {
		let qualified = some!(qualify_xml_id(xml_id, current_module));
		let mut locations = vec![];
		if let Some(key) = _G(&qualified)
			&& let Some(record) = self.index.records.get(&RecordId::from(key))
		{
			locations.push(record.location.clone().into());
		}
		locations.extend(self.xml_id_uses(&qualified));
		locations.truncate(self.references_limit(path));
		Ok(Some(locations))
	}

	/// The uses of the qualified XML id `qualified`, sorted.
	pub(crate) fn xml_id_uses(&self, qualified: &str) -> Vec<Location> {
		let Some((module, name)) = qualified.split_once('.') else {
			return vec![];
		};
		let owner: Option<ModuleName> = _G(module).map(Into::into);
		let files = self.sources_seeing(owner, &["py", "xml", "csv"]);
		let mut uses = (files.par_iter())
			.flat_map_iter(|file| {
				let Some(contents) = self.source_text(file) else {
					return vec![];
				};
				// within its own module an id may be written without the module
				let own_module = owner.is_some() && self.index.find_module_of(file) == owner;
				xml_id_uses_in(file, &contents, qualified, own_module.then_some(name))
			})
			.collect::<Vec<_>>();
		sort_locations(&mut uses);
		uses
	}

	/// Where the record `qualified` writes its id: the value of its `id=` attribute.
	pub(crate) fn xml_id_definition(&self, qualified: &str) -> Option<Location> {
		let (_, name) = qualified.split_once('.')?;
		let record: Location = self
			.index
			.records
			.get(&RecordId::from(_G(qualified)?))?
			.location
			.clone()
			.into();
		let contents = self.source_text(&record.uri.to_file_path()?)?;
		let rope = Rope::from_str(&contents);
		let start: ByteOffset = rope_conv(record.range.start, rope.slice(..));
		let end: ByteOffset = rope_conv(record.range.end, rope.slice(..));
		let text = contents.get(start.0..end.0)?;
		let offset = ["\"", "'"]
			.iter()
			.find_map(|quote| text.find(&format!(" id={quote}{name}{quote}")))?;
		let value = start.0 + offset + " id=\"".len();
		Some(Location {
			uri: record.uri,
			range: rope_conv((value..value + name.len()).map_unit(ByteOffset), rope.slice(..)),
		})
	}

	/// The source files, with one of `extensions`, of the loaded modules that can refer to what
	/// `module` defines: itself and the modules depending on it (all loaded modules if unknown).
	fn sources_seeing(&self, module: Option<ModuleName>, extensions: &[&str]) -> Vec<PathBuf> {
		let mut dirs = vec![];
		for root in self.index.roots.iter() {
			for (name, entry) in root.value() {
				if !entry.loaded.load(Relaxed) {
					continue;
				}
				let name: ModuleName = *name;
				if let Some(module) = module
					&& name != module
					&& !self.index.resolve_transitive_dependencies(name).contains(&module)
				{
					continue;
				}
				dirs.push(root.key().join(entry.path.as_str()));
			}
		}
		let mut files = vec![];
		for dir in dirs {
			collect_sources(&dir, extensions, &mut files);
		}
		files
	}

	/// The text of `file`, as the editor has it if it is open.
	pub(crate) fn source_text(&self, file: &Path) -> Option<String> {
		if let Some(document) = file.to_str().and_then(|key| self.documents.get(key)) {
			return Some(String::from(&document.rope));
		}
		test_utils::fs::read_to_string(file).ok()
	}

	fn references_limit(&self, path: &Path) -> usize {
		self.workspaces
			.find_workspace_of(path, |_, ws| ws.references.limit)
			.unwrap_or_else(|| self.project_config.references_limit.load(Relaxed))
	}
}

/// Recursively collects the files with one of `extensions` below `dir`, leaving out what the
/// index leaves out too (vendored code, migrations) and hidden directories.
fn collect_sources(dir: &Path, extensions: &[&str], out: &mut Vec<PathBuf>) {
	collect_sources_except(dir, extensions, &["node_modules", "migrations", "upgrades", "lib"], out);
}

fn collect_sources_except(dir: &Path, extensions: &[&str], left_out: &[&str], out: &mut Vec<PathBuf>) {
	let Ok(entries) = std::fs::read_dir(dir) else {
		return;
	};
	for entry in entries.flatten() {
		let path = entry.path();
		let Ok(kind) = entry.file_type() else { continue };
		let name = entry.file_name();
		let name = name.to_string_lossy();
		if kind.is_dir() {
			if !(name.starts_with('.') || left_out.contains(&&*name)) {
				collect_sources_except(&path, extensions, left_out, out);
			}
		} else if (path.extension().and_then(|ext| ext.to_str())).is_some_and(|ext| extensions.contains(&ext)) {
			out.push(path);
		}
	}
}

/// Whether `place` is the name in `definition`, which starts at `def` for a method.
pub(crate) fn defines(definition: &Location, place: &Location) -> bool {
	let (start, name) = (definition.range.start, place.range.start);
	definition.uri == place.uri && start.line == name.line && start.character <= name.character
}

pub(crate) fn sort_locations(locations: &mut [Location]) {
	locations.sort_by(|a, b| {
		(a.uri.as_str(), a.range.start.line, a.range.start.character).cmp(&(
			b.uri.as_str(),
			b.range.start.line,
			b.range.start.character,
		))
	});
}

/// Runs `f` on each of `files` on threads of its own rather than rayon's. Resolving types may
/// populate a model, which holds the model while it waits on rayon; a rayon worker waiting there
/// can be handed another file, and block forever on the model its own thread holds.
///
/// Stops at `until`, and says how many files were not read by then.
fn scan<T: Send>(files: &[PathBuf], until: Option<Instant>, f: impl Fn(&Path) -> Vec<T> + Sync) -> (Vec<T>, usize) {
	let next = std::sync::atomic::AtomicUsize::new(0);
	let threads = std::thread::available_parallelism()
		.map_or(4, |n| n.get())
		.min(files.len())
		.max(1);
	let read = std::sync::atomic::AtomicUsize::new(0);
	let failed = std::sync::Mutex::new(vec![]);
	// One file failing must not cost what was found in the others.
	let try_file = |file: &Path| {
		let found = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(file))).ok()?;
		read.fetch_add(1, Relaxed);
		Some(found)
	};
	let mut found: Vec<T> = std::thread::scope(|scope| {
		let workers = (0..threads)
			.map(|_| {
				scope.spawn(|| {
					let mut found = vec![];
					while until.is_none_or(|until| Instant::now() < until)
						&& let Some(file) = files.get(next.fetch_add(1, Relaxed))
					{
						match try_file(file) {
							Some(uses) => found.extend(uses),
							None => failed.lock().unwrap().push(file),
						}
					}
					found
				})
			})
			.collect::<Vec<_>>();
		(workers.into_iter())
			.flat_map(|worker| worker.join().unwrap_or_default())
			.collect()
	});
	// what failed may only have waited too long for a model another thread was busy with
	for file in failed.into_inner().unwrap() {
		warn!("reading {} again", file.display());
		found.extend(try_file(file).into_iter().flatten());
	}
	(found, files.len() - read.load(Relaxed))
}

/// Which files are read, and until when.
#[derive(Default)]
pub(crate) struct Search {
	/// Folders read first, listing every place that holds the name.
	pub first: Vec<PathBuf>,
	pub until: Option<Instant>,
}

impl Search {
	pub(crate) fn covers(&self, file: &Path) -> bool {
		self.first.iter().any(|folder| file.starts_with(folder))
	}

	/// The files of [`first`](Self::first), migration scripts included.
	pub(crate) fn files(&self) -> Vec<PathBuf> {
		let mut files = vec![];
		for folder in &self.first {
			collect_sources_except(
				folder,
				&["py", "xml", "js", "csv"],
				&["node_modules", "lib", "i18n"],
				&mut files,
			);
		}
		files.sort();
		files.dedup();
		files
	}

	pub(crate) fn scan<T: Send>(&self, files: &[PathBuf], f: impl Fn(&Path) -> Vec<T> + Sync) -> (Vec<T>, usize) {
		scan(files, self.until, f)
	}
}

/// What a place that holds the name of a field or method is, if not an attribute whose value has
/// a known model.
enum PythonName<'a> {
	/// A local variable, a comment, a word in a text.
	Nothing,
	Unknown,
	/// Its definition in a class of these models.
	DefinedOn(Vec<&'a str>),
}

/// What a name in the body of `class` is. One that is no model may stand for one, as the schema of
/// an API does.
fn on_class<'a>(class: Node<'_>, contents: &'a str) -> PythonName<'a> {
	match class_models(class, contents) {
		models if models.is_empty() => PythonName::Unknown,
		models => PythonName::DefinedOn(models),
	}
}

fn name_in_python<'a>(root: Node<'_>, contents: &'a str, start: usize, name: &str) -> PythonName<'a> {
	let Some(node) = root.descendant_for_byte_range(start, start + name.len()) else {
		return PythonName::Nothing;
	};
	let Some(parent) = node.parent() else {
		return PythonName::Nothing;
	};
	let is = |field: &str| parent.child_by_field_name(field) == Some(node);
	match (node.kind(), parent.kind()) {
		("comment", _) => PythonName::Nothing,
		("identifier", "attribute") if is("attribute") => PythonName::Unknown,
		("identifier", "keyword_argument") if is("name") => PythonName::Unknown,
		("identifier", "function_definition" | "assignment") if is("name") || is("left") => {
			let mut block = parent.parent();
			while let Some(outer) = block
				&& matches!(outer.kind(), "decorated_definition" | "expression_statement")
			{
				block = outer.parent();
			}
			match block.and_then(|block| block.parent()) {
				Some(class) if class.kind() == "class_definition" => on_class(class, contents),
				_ => PythonName::Nothing,
			}
		}
		// compute=_compute_total, in the body of the class: a method, not a variable
		("identifier", _) => {
			let mut outer = Some(parent);
			while let Some(current) = outer
				&& !matches!(current.kind(), "class_definition" | "function_definition" | "lambda")
			{
				outer = current.parent();
			}
			match outer {
				Some(class) if class.kind() == "class_definition" => on_class(class, contents),
				_ => PythonName::Nothing,
			}
		}
		_ => {
			let mut string = Some(node);
			while let Some(outer) = string
				&& outer.kind() != "string"
			{
				string = outer.parent();
			}
			let docstring = (string.and_then(|string| string.parent()))
				.is_some_and(|outer| matches!(outer.kind(), "expression_statement" | "module" | "block"));
			if docstring || !reads_as_name(contents, start, name) {
				PythonName::Nothing
			} else {
				PythonName::Unknown
			}
		}
	}
}

/// The places holding `name` in a file whose names are not resolved.
fn names_outside_comments(file: &Path, contents: &str, name: &str) -> Vec<PropertyUse> {
	let Some(uri) = Uri::from_file_path(file) else {
		return vec![];
	};
	let rope = Rope::from_str(contents);
	(names_in(contents, 0..contents.len(), name).into_iter())
		.filter(|&start| reads_as_name(contents, start, name) && !in_comment(file, contents, start))
		.map(|start| PropertyUse {
			location: Location {
				uri: uri.clone(),
				range: rope_conv((start..start + name.len()).map_unit(ByteOffset), rope.slice(..)),
			},
			caller: None,
			belongs: Belongs::Unknown,
		})
		.collect()
}

/// `xml_id` with its module, `current_module` if it has none.
pub(crate) fn qualify_xml_id(xml_id: &str, current_module: Option<ModuleName>) -> Option<String> {
	if xml_id.contains('.') {
		Some(xml_id.to_string())
	} else {
		Some(format!("{}.{xml_id}", _R(current_module?)))
	}
}

/// Whose field or method a place names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Belongs {
	/// The one asked for.
	Symbol,
	/// That of a model that has one too.
	Model(ModelName),
	/// What it is used on is not known.
	Unknown,
}

/// A place naming a field or method; `caller` is set on calls of a method.
pub(crate) struct PropertyUse {
	pub location: Location,
	pub caller: Option<CallHierarchyItem>,
	pub belongs: Belongs,
}

/// The start of each `name` in `scope` of `contents` that is a whole name, as in a field path.
pub(crate) fn names_in(contents: &str, scope: core::ops::Range<usize>, name: &str) -> Vec<usize> {
	let is_name_char = |c: char| c.is_alphanumeric() || c == '_';
	let Some(text) = contents.get(scope.clone()) else {
		return vec![];
	};
	(text.match_indices(name))
		.map(|(start, _)| scope.start + start)
		.filter(|&start| {
			let before = contents[..start].chars().next_back();
			let after = contents[start + name.len()..].chars().next();
			!before.is_some_and(is_name_char) && !after.is_some_and(is_name_char)
		})
		.collect()
}

/// The method or function around `node`, as a call hierarchy item.
fn caller_of(node: Node<'_>, uri: &Uri, file: &Path, contents: &str, rope: &Rope) -> Option<CallHierarchyItem> {
	let mut function = node.parent();
	while let Some(current) = function
		&& current.kind() != "function_definition"
	{
		function = current.parent();
	}
	let function = function?;
	let name = function.child_by_field_name("name")?;
	let name_text = contents[name.byte_range()].to_string();
	let model = enclosing_class(function).and_then(|class| class_models(class, contents).into_iter().next());
	let callable = match model {
		Some(model) => CallableId::method(model, &name_text),
		None => CallableId::function(file.to_string_lossy(), &name_text),
	};
	let range = |node: Node<'_>| rope_conv(node.byte_range().map_unit(ByteOffset), rope.slice(..));
	Some(CallHierarchyItem {
		name: name_text,
		kind: if model.is_some() {
			SymbolKind::METHOD
		} else {
			SymbolKind::FUNCTION
		},
		tags: None,
		detail: model.map(String::from),
		uri: uri.clone(),
		range: range(function),
		selection_range: range(name),
		data: serde_json::to_value(CallHierarchyData { callable }).ok(),
	})
}

fn enclosing_class(node: Node<'_>) -> Option<Node<'_>> {
	let mut node = node.parent();
	while let Some(current) = node {
		if current.kind() == "class_definition" {
			return Some(current);
		}
		node = current.parent();
	}
	None
}

/// The models an Odoo class defines or extends: its `_name`, else its `_inherit`s.
fn class_models<'a>(class: Node<'_>, contents: &'a str) -> Vec<&'a str> {
	let Some(body) = class.child_by_field_name("body") else {
		return vec![];
	};
	let mut name = None;
	let mut inherits = vec![];
	for statement in body.named_children(&mut body.walk()) {
		let Some(assignment) = statement.python_nth_named_child_matching::<0>("assignment") else {
			continue;
		};
		let (Some(left), Some(right)) = (
			assignment.child_by_field_name("left"),
			assignment.child_by_field_name("right"),
		) else {
			continue;
		};
		let strings = || {
			PreTravel::new(right)
				.filter(|node| node.kind() == "string_content")
				.map(|node| &contents[node.byte_range()])
				.collect::<Vec<_>>()
		};
		match &contents[left.byte_range()] {
			"_name" => name = strings().into_iter().next(),
			"_inherit" => inherits = strings(),
			_ => {}
		}
	}
	match name {
		Some(name) => vec![name],
		None => inherits,
	}
}

/// Where a file refers to the XML id `qualified`, or to `unqualified` (its name without the
/// module) when the file belongs to the id's module. A definition (`id="..."`) is not a use.
fn xml_id_uses_in(file: &Path, contents: &str, qualified: &str, unqualified: Option<&str>) -> Vec<Location> {
	let needles = core::iter::once(qualified).chain(unqualified);
	let is_id_char = |c: char| c.is_alphanumeric() || c == '_' || c == '.';
	let mut ranges = vec![];
	for needle in needles {
		let qualified_needle = needle.contains('.');
		for (start, _) in contents.match_indices(needle) {
			let end = start + needle.len();
			let before = contents[..start].chars().next_back();
			let after = contents[end..].chars().next();
			if before.is_some_and(is_id_char) || after.is_some_and(is_id_char) {
				continue;
			}
			// a bare name is only taken where ids are written: in quotes, `ref(..)`, `%(..)d`,
			// a comma-separated list
			let delimited =
				matches!(before, Some('"' | '\'' | '(' | ',')) && matches!(after, Some('"' | '\'' | ')' | ','));
			if !qualified_needle && !delimited {
				continue;
			}
			let attribute = contents[..start].trim_end_matches(['"', '\'']).trim_end();
			if let Some(prefix) = attribute.strip_suffix("id=")
				&& prefix.ends_with(char::is_whitespace)
			{
				continue;
			}
			ranges.push(start..end);
		}
	}
	if ranges.is_empty() {
		return vec![];
	}
	let Some(uri) = Uri::from_file_path(file) else {
		return vec![];
	};
	let rope = Rope::from_str(contents);
	(ranges.into_iter())
		.map(|range| Location {
			uri: uri.clone(),
			range: rope_conv(range.map_unit(ByteOffset), rope.slice(..)),
		})
		.collect()
}

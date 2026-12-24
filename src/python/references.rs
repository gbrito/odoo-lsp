//! Uses of fields, methods and XML ids across the loaded modules, for `textDocument/references`.
//!
//! Nothing indexes uses ahead of time: a request reads the sources of the modules that can see
//! the symbol, skips files that do not mention it, and only parses (and for Python, type-checks)
//! the rest.

use std::collections::{HashMap, HashSet, VecDeque};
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

/// What the default of a field is named by in a context.
pub(crate) const DEFAULT: &str = "default_";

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
	/// `search` every other place holding that name. Also which files were not read in time.
	pub(crate) fn property_uses(
		&self,
		model: ModelName,
		prop: &str,
		search: &Search,
	) -> (Vec<PropertyUse>, Vec<PathBuf>) {
		let owners = self.property_owners(model, prop);
		let family = (owners.iter())
			.flat_map(|&owner| self.model_family(owner, prop))
			// every model inherits from `base`: `self` in a class extending it can be any
			.filter(|&model| _R(model) != "base" || self.has_property(model, prop))
			.collect::<HashSet<_>>();
		let files = self.files_seeing(&owners, search);
		search.scan(&files, |file| {
			let Some(contents) = self.source_text(file) else {
				return Some(vec![]);
			};
			if !contents.contains(prop) {
				return Some(vec![]);
			}
			let mut uses = match file.extension().and_then(|ext| ext.to_str()) {
				Some("py") => self.property_uses_in(file, &contents, &family, prop, search)?,
				Some("xml") => self.xml_property_uses_in(file, &contents, &family, prop, search)?,
				Some("csv") => self.csv_property_uses_in(file, &contents, &family, prop),
				_ => names_outside_comments(file, &contents, prop),
			};
			let mut records = field_records_in(&contents, &family, prop);
			records.retain(|&start| !in_comment(file, &contents, start));
			uses.extend(places_at(file, &contents, records, prop, Belongs::Symbol));
			if !search.covers(file) {
				uses.retain(|use_| use_.belongs == Belongs::Symbol);
			}
			Some(uses)
		})
	}

	/// The columns of a data file named after its model, and what its rows hold.
	fn csv_property_uses_in(
		&self,
		file: &Path,
		contents: &str,
		family: &HashSet<ModelName>,
		prop: &str,
	) -> Vec<PropertyUse> {
		let model = (file.file_stem().and_then(|stem| _G(stem.to_str()?))).map(ModelName::from);
		let mut uses = names_outside_comments(file, contents, prop);
		for use_ in &mut uses {
			if use_.location.range.start.line == 0 {
				use_.belongs = self.belongs(model, family, prop);
			}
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
		let files = match self.index.models.get(&model) {
			Some(entry) => (entry.base.iter().chain(&entry.descendants))
				.map(|class| class.0.path)
				.collect::<HashSet<_>>(),
			None => return false,
		};
		(files.into_iter()).any(|file| {
			self.any_class_of(model, &file.to_path(), prop, |class, contents| {
				let Some(body) = class.child_by_field_name("body") else {
					return false;
				};
				(names_in(contents, body.byte_range(), prop).into_iter())
					.any(|start| defined_in_class(class, start, prop).is_some())
			})
		})
	}

	/// Whether `f` holds for a class of `model` in `file`, which has to contain `needle`.
	fn any_class_of(&self, model: ModelName, file: &Path, needle: &str, f: impl Fn(Node<'_>, &str) -> bool) -> bool {
		let Some(contents) = self.source_text(file).filter(|contents| contents.contains(needle)) else {
			return false;
		};
		let Ok(ast) = crate::index::parse_python(&contents) else {
			return false;
		};
		PreTravel::new(ast.root_node()).any(|node| {
			node.kind() == "class_definition"
				&& class_models(node, &contents).contains(&_R(model))
				&& f(node, &contents)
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
	/// A file there that names an owner is one, whatever its module depends on:
	/// `if "x.parcel" in self.env`.
	pub(crate) fn files_seeing(&self, owners: &[ModelName], search: &Search) -> Vec<PathBuf> {
		let modules = (owners.iter())
			.map(|&owner| self.module_of_model(owner))
			.collect::<HashSet<_>>();
		let names_an_owner = |file: &Path| {
			(self.source_text(file)).is_some_and(|contents| {
				(owners.iter()).any(|&owner| places_of_model(&contents, _R(owner)).any(|(_, quoted)| quoted))
			})
		};
		let mut files = (search.files.par_iter())
			.filter(|file| {
				let Some(module) = self.index.find_module_of(file) else {
					return true;
				};
				(modules.iter()).any(|owner| owner.is_none_or(|owner| self.sees(module, owner))) || names_an_owner(file)
			})
			.cloned()
			.collect::<Vec<_>>();
		for module in modules {
			files.extend(self.sources_seeing(module, &["py", "xml"]));
		}
		each_once(files)
	}

	/// Whether `module` is, or depends on, `other`.
	fn sees(&self, module: ModuleName, other: ModuleName) -> bool {
		module == other || self.index.resolve_transitive_dependencies(module).contains(&other)
	}

	/// Uses of `prop` on one of `family` in a Python file, and its other places in the file.
	/// None if there was no time for it.
	fn property_uses_in(
		&self,
		file: &Path,
		contents: &str,
		family: &HashSet<ModelName>,
		prop: &str,
		search: &Search,
	) -> Option<Vec<PropertyUse>> {
		let Ok(ast) = crate::index::parse_python(contents) else {
			return Some(names_outside_comments(file, contents, prop));
		};
		let uri = Uri::from_file_path(file)?;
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
			if search.expired() {
				return None;
			}
			let model =
				self.index
					.sure_model_of_range(top, object.byte_range().map_unit(ByteOffset), contents, current_path);
			seen.insert(attribute.start_byte());
			let called = (node.parent())
				.is_some_and(|call| call.kind() == "call" && call.child_by_field_name("function") == Some(node));
			uses.push(PropertyUse {
				location: location(attribute.byte_range()),
				caller: called.then(|| caller_of(node, &uri, file, contents, &rope)).flatten(),
				belongs: self.belongs(model, family, prop),
				defines: false,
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
								.and_then(|top| self.index.sure_model_of_range(top, range, contents, current_path))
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
					if search.expired() {
						return None;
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
							defines: false,
						});
					}
				}
			}
		}

		// {"default_prop": ..}, with_context(default_prop=..)
		let default = format!("{DEFAULT}{prop}");
		for start in names_in(contents, 0..contents.len(), &default) {
			if matches!(name_in_python(root, contents, start, &default), PythonName::Unknown) {
				uses.push(PropertyUse {
					location: location(start + DEFAULT.len()..start + default.len()),
					caller: None,
					belongs: Belongs::Unknown,
					defines: false,
				});
			}
		}
		for start in names_in(contents, 0..contents.len(), prop) {
			if seen.contains(&start) {
				continue;
			}
			let (belongs, defines) = match name_in_python(root, contents, start, prop) {
				PythonName::Nothing => continue,
				PythonName::Word => (Belongs::Word, false),
				PythonName::Unknown => (Belongs::Unknown, false),
				PythonName::On(models, defines) => {
					let belongs = (models.iter())
						.map(|model| self.belongs(_G(model).map(Into::into), family, prop))
						.max_by_key(|belongs| *belongs == Belongs::Symbol)
						.unwrap_or(Belongs::Unknown);
					(belongs, defines)
				}
			};
			uses.push(PropertyUse {
				location: location(start..start + prop.len()),
				caller: None,
				belongs,
				defines,
			});
		}
		Some(uses)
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
	/// field or method `prop` of one can be reached through any of them.
	fn model_family(&self, model: ModelName, prop: &str) -> HashSet<ModelName> {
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
		for (relatives, up) in [(&parents, true), (&children, false)] {
			let mut seen = HashSet::from([model]);
			let mut queue = vec![model];
			while let Some(current) = queue.pop() {
				for &relative in relatives.get(&current).into_iter().flatten() {
					let (child, parent) = if up { (current, relative) } else { (relative, current) };
					if !seen.contains(&relative) && !self.hides(child, parent, prop) {
						seen.insert(relative);
						queue.push(relative);
					}
				}
			}
			family.extend(seen);
		}
		family
	}

	/// Whether `child` has a `prop` of its own instead of that of `parent`, which it only holds a
	/// record of: `_inherits = {"parent": "parent_id"}`.
	fn hides(&self, child: ModelName, parent: ModelName, prop: &str) -> bool {
		let base = (self.index.models.get(&child)).and_then(|entry| Some(entry.base.as_ref()?.0.path));
		base.is_some_and(|base| {
			self.any_class_of(child, &base.to_path(), "_inherits", |class, contents| {
				(class_strings(class, contents, "_inherits")).is_some_and(|parents| parents.contains(&_R(parent)))
			})
		}) && self.declares_property(child, prop)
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
		match test_utils::fs::read_to_string(file) {
			// one odd byte is no reason to leave a file out
			Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
				Some(String::from_utf8_lossy(&std::fs::read(file).ok()?).into_owned())
			}
			contents => contents.ok(),
		}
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
	let Ok(entries) = std::fs::read_dir(dir) else {
		return;
	};
	for entry in entries.flatten() {
		let path = entry.path();
		let Ok(kind) = entry.file_type() else { continue };
		let name = entry.file_name();
		let name = name.to_string_lossy();
		if kind.is_dir() {
			if !(name.starts_with('.') || matches!(&*name, "node_modules" | "migrations" | "upgrades" | "lib")) {
				collect_sources(&path, extensions, out);
			}
		} else if has_extension(&path, extensions) {
			out.push(path);
		}
	}
}

/// `files` without those that are one before them by another path, through a link to their folder.
pub(crate) fn each_once(mut files: Vec<PathBuf>) -> Vec<PathBuf> {
	let mut folders = HashMap::<PathBuf, PathBuf>::new();
	let mut seen = HashSet::new();
	files.retain(|file| {
		let (Some(folder), Some(name)) = (file.parent(), file.file_name()) else {
			return true;
		};
		if !folders.contains_key(folder) {
			let real = folder.canonicalize().unwrap_or_else(|_| folder.to_path_buf());
			folders.insert(folder.to_path_buf(), real);
		}
		seen.insert(folders[folder].join(name))
	});
	files
}

fn has_extension(path: &Path, extensions: &[&str]) -> bool {
	(path.extension().and_then(|ext| ext.to_str())).is_some_and(|ext| extensions.contains(&ext))
}

/// Every file below `folders` that can hold the name of a field, migration scripts and what a link
/// leads to included; not vendored JavaScript, nor translations. Each is read once, by its own
/// path rather than that of a link to it.
fn all_sources(folders: &[PathBuf]) -> Vec<PathBuf> {
	let mut files = vec![];
	let mut seen = HashSet::new();
	let mut folders = folders.to_vec();
	let mut links = VecDeque::new();
	while let Some(folder) = folders.pop().or_else(|| links.pop_front()) {
		let (Ok(real), Ok(entries)) = (folder.canonicalize(), std::fs::read_dir(&folder)) else {
			continue;
		};
		if !seen.insert(real) {
			continue;
		}
		for entry in entries.flatten() {
			let path = entry.path();
			let is_link = entry.file_type().is_ok_and(|kind| kind.is_symlink());
			let name = entry.file_name();
			let name = name.to_string_lossy();
			if path.is_dir() {
				let vendored = name == "lib" && folder.file_name().is_some_and(|folder| folder == "static");
				if vendored || name.starts_with('.') || matches!(&*name, "node_modules" | "i18n" | "__pycache__") {
					continue;
				}
				if is_link {
					links.push_back(path);
				} else {
					folders.push(path);
				}
			} else if has_extension(&path, &["py", "xml", "js", "csv", "json", "sql"]) && !name.ends_with(".min.js") {
				files.push((is_link, path));
			}
		}
	}
	files.retain(|(is_link, path)| {
		let beside = || Some(path.canonicalize().ok()?.parent()?.to_path_buf());
		!is_link || beside().is_none_or(|folder| !seen.contains(&folder))
	});
	files.into_iter().map(|(_, path)| path).collect()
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
/// Stops at `until`, and says which files were not read by then: `f` gives None for one it had no
/// time to finish.
fn scan<T: Send>(
	files: &[PathBuf],
	until: Option<Instant>,
	f: impl Fn(&Path) -> Option<Vec<T>> + Sync,
) -> (Vec<T>, Vec<PathBuf>) {
	let next = std::sync::atomic::AtomicUsize::new(0);
	let threads = std::thread::available_parallelism()
		.map_or(4, |n| n.get())
		.min(files.len())
		.max(1);
	let read = (files.iter())
		.map(|_| std::sync::atomic::AtomicBool::new(false))
		.collect::<Vec<_>>();
	let failed = std::sync::Mutex::new(vec![]);
	// One file failing must not cost what was found in the others.
	let try_file = |nth: usize| {
		let found = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&files[nth]))).ok()?;
		read[nth].store(found.is_some(), Relaxed);
		Some(found.unwrap_or_default())
	};
	let mut found: Vec<T> = std::thread::scope(|scope| {
		let workers = (0..threads)
			.map(|_| {
				scope.spawn(|| {
					let mut found = vec![];
					while until.is_none_or(|until| Instant::now() < until) {
						let nth = next.fetch_add(1, Relaxed);
						if nth >= files.len() {
							break;
						}
						match try_file(nth) {
							Some(uses) => found.extend(uses),
							None => failed.lock().unwrap().push(nth),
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
	for nth in failed.into_inner().unwrap() {
		warn!("reading {} again", files[nth].display());
		found.extend(try_file(nth).into_iter().flatten());
	}
	let unread = (files.iter().zip(read))
		.filter(|(_, read)| !read.load(Relaxed))
		.map(|(file, _)| file.clone())
		.collect();
	(found, unread)
}

/// Which files are read, and until when.
#[derive(Default)]
pub(crate) struct Search {
	/// Folders read first, listing every place that holds the name.
	first: Vec<PathBuf>,
	/// The files in them.
	pub files: Vec<PathBuf>,
	until: Option<Instant>,
}

impl Search {
	pub(crate) fn new(first: Vec<PathBuf>, until: Instant) -> Self {
		let mut files = all_sources(&first);
		files.sort();
		files.dedup();
		Self {
			first,
			files,
			until: Some(until),
		}
	}

	pub(crate) fn covers(&self, file: &Path) -> bool {
		self.first.iter().any(|folder| file.starts_with(folder))
	}

	pub(crate) fn expired(&self) -> bool {
		self.until.is_some_and(|until| Instant::now() >= until)
	}

	pub(crate) fn scan<T: Send>(
		&self,
		files: &[PathBuf],
		f: impl Fn(&Path) -> Option<Vec<T>> + Sync,
	) -> (Vec<T>, Vec<PathBuf>) {
		scan(files, self.until, f)
	}
}

/// What a place that holds the name of a field or method is, if not an attribute whose value has
/// a known model.
enum PythonName<'a> {
	/// A local variable, a comment.
	Nothing,
	/// A word in a text.
	Word,
	Unknown,
	/// A name in the body of a class of these models, and whether that defines it.
	On(Vec<&'a str>, bool),
}

/// What a name in the body of `class` is. One that is no model may stand for one, as the schema of
/// an API does.
fn on_class<'a>(class: Node<'_>, contents: &'a str, defines: bool) -> PythonName<'a> {
	PythonName::On(class_models(class, contents), defines)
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
				Some(class) if class.kind() == "class_definition" => on_class(class, contents, true),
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
				Some(class) if class.kind() == "class_definition" => on_class(class, contents, false),
				_ => PythonName::Nothing,
			}
		}
		_ => {
			let Some(string) = string_around(root, start..start + name.len()) else {
				return PythonName::Nothing;
			};
			if reads_as_name(contents, start, name) || is_code(&contents[string.byte_range()]) {
				PythonName::Unknown
			} else {
				PythonName::Word
			}
		}
	}
}

/// The string that has `range`, unless it is a docstring.
pub(crate) fn string_around(root: Node<'_>, range: core::ops::Range<usize>) -> Option<Node<'_>> {
	let mut string = root.descendant_for_byte_range(range.start, range.end)?;
	while string.kind() != "string" {
		string = string.parent()?;
	}
	let is_docstring =
		(string.parent()).is_some_and(|outer| matches!(outer.kind(), "expression_statement" | "module" | "block"));
	(!is_docstring).then_some(string)
}

/// Whether `string`, a Python string, is SQL or a list of fields: `"sequence, name desc"`.
pub(crate) fn is_code(string: &str) -> bool {
	let text = string
		.trim_start_matches(|c: char| c.is_ascii_alphabetic())
		.trim_matches(['"', '\'']);
	is_sql(text)
		|| text.split(',').all(|part| {
			let mut words = part.split_whitespace();
			(words.next()).is_none_or(|name| {
				name.chars()
					.all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | ':'))
			}) && words.all(|word| matches!(&*word.to_ascii_lowercase(), "asc" | "desc" | "nulls" | "first" | "last"))
		})
}

/// Whether `text` reads as a piece of SQL. A sentence may well be taken for one, but no query for
/// a sentence: a place in it would only be counted.
pub(crate) fn is_sql(text: &str) -> bool {
	const WORDS: &[&str] = &[
		"ALTER", "AND", "AS", "AVG", "CHECK", "COALESCE", "COUNT", "DELETE", "DISTINCT", "EXCLUDE", "FROM", "GROUP",
		"HAVING", "INDEX", "INSERT", "JOIN", "LIMIT", "MAX", "MIN", "OR", "ORDER", "SELECT", "SET", "SUM", "UNIQUE",
		"UPDATE", "VALUES", "WHERE",
	];
	const LOWER: &[(&str, &str)] = &[
		("unique", "("),
		("check", "("),
		("select ", "from "),
		("update ", "set "),
		("delete ", "from "),
		("insert ", "into "),
		("where ", "="),
		("order ", "by "),
		("group ", "by "),
		("join ", " on "),
	];
	const PARAMETERS: &[&str] = &[
		"= %s", "=%s", "= %(", "=%(", " in %s", " IN %s", "like %s", "LIKE %s", " any(", " ANY(",
	];
	let text = text.split_whitespace().collect::<Vec<_>>().join(" ") + " ";
	(text.split(|c: char| !c.is_alphanumeric() && c != '_')).any(|word| WORDS.contains(&word))
		|| (LOWER.iter()).any(|(first, then)| text.split_once(first).is_some_and(|(_, rest)| rest.contains(then)))
		|| PARAMETERS.iter().any(|parameter| text.contains(parameter))
}

/// The places holding `name` in a file whose names are not resolved.
fn names_outside_comments(file: &Path, contents: &str, name: &str) -> Vec<PropertyUse> {
	let csv = has_extension(file, &["csv"]);
	let default = format!("{DEFAULT}{name}");
	let defaults = (names_in(contents, 0..contents.len(), &default).into_iter()).map(|start| start + DEFAULT.len());
	let (names, words) = (names_in(contents, 0..contents.len(), name).into_iter())
		.chain(defaults)
		.filter(|&start| !in_comment(file, contents, start))
		.partition(|&start| {
			let around = |c: Option<char>| c.is_none_or(|c| matches!(c, ',' | ';' | '/' | '"' | '\r' | '\n'));
			!csv || reads_as_name(contents, start, name)
				|| around(contents[..start].chars().next_back())
					&& around(contents[start + name.len()..].chars().next())
		});
	let mut places = places_at(file, contents, names, name, Belongs::Unknown);
	places.extend(places_at(file, contents, words, name, Belongs::Word));
	places
}

/// The uses of `name` at `starts`, which all belong to the same.
fn places_at(file: &Path, contents: &str, starts: Vec<usize>, name: &str, belongs: Belongs) -> Vec<PropertyUse> {
	if starts.is_empty() {
		return vec![];
	}
	let Some(uri) = Uri::from_file_path(file) else {
		return vec![];
	};
	let rope = Rope::from_str(contents);
	(starts.into_iter())
		.map(|start| PropertyUse {
			location: Location {
				uri: uri.clone(),
				range: rope_conv((start..start + name.len()).map_unit(ByteOffset), rope.slice(..)),
			},
			caller: None,
			belongs,
			defines: false,
		})
		.collect()
}

/// Where `prop` is in the ids of the records of a field of one of `family`, or of its choices:
/// `field_x_parcel__state` and `selection__x_parcel__state__draft`.
fn field_records_in(contents: &str, family: &HashSet<ModelName>, prop: &str) -> Vec<usize> {
	let is_name = |c: char| c.is_alphanumeric() || c == '_';
	(contents.match_indices(&format!("__{prop}")))
		.map(|(at, _)| at)
		.filter(|&at| {
			let rest = &contents[at + "__".len() + prop.len()..];
			let id = &contents[..at];
			let id = &id[id.trim_end_matches(is_name).len()..];
			let Some(mangled) = id.strip_prefix("field_").or_else(|| id.strip_prefix("selection__")) else {
				return false;
			};
			(rest.starts_with("__") || !rest.starts_with(is_name))
				&& (family.iter()).any(|&model| _R(model).replace('.', "_") == mangled)
		})
		.map(|at| at + "__".len())
		.collect()
}

/// Where `contents` has the name of `model`, not the first part of a longer one, and whether it is
/// all of a string, an element or a value.
pub(crate) fn places_of_model<'a>(contents: &'a str, model: &'a str) -> impl Iterator<Item = (usize, bool)> + 'a {
	(names_in(contents, 0..contents.len(), model).into_iter()).filter_map(move |start| {
		let before = contents[..start].chars().next_back();
		let after = &contents[start + model.len()..];
		// `sale.order` in `sale.order.line`, or in `x_sale.order`
		let part = before == Some('.')
			|| (after.strip_prefix('.'))
				.is_some_and(|rest| rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'));
		let quoted = matches!(before, Some('"' | '\'' | '>' | '.' | ',') | None)
			&& matches!(after.chars().next(), Some('"' | '\'' | '<' | ',') | None);
		(!part).then_some((start, quoted))
	})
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
	/// None: it is a word in a text.
	Word,
}

/// A place naming a field or method; `caller` is set on calls of a method.
pub(crate) struct PropertyUse {
	pub location: Location,
	pub caller: Option<CallHierarchyItem>,
	pub belongs: Belongs,
	/// Whether it is in the statement that defines a field or method, as its name.
	pub defines: bool,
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

/// The statement in the body of `class` that defines `prop`, whose name is at `start`.
fn defined_in_class<'node>(class: Node<'node>, start: usize, prop: &str) -> Option<Node<'node>> {
	let name = class.descendant_for_byte_range(start, start + prop.len())?;
	let statement = name.parent()?;
	let defines = match statement.kind() {
		"function_definition" => statement.child_by_field_name("name") == Some(name),
		"assignment" => statement.child_by_field_name("left") == Some(name),
		_ => false,
	};
	(defines && enclosing_class(statement) == Some(class) && !within_function(statement, class)).then_some(statement)
}

/// Whether `node` is in a method of `class`.
fn within_function(node: Node<'_>, class: Node<'_>) -> bool {
	let mut outer = node.parent();
	while let Some(current) = outer
		&& current != class
	{
		if current.kind() == "function_definition" {
			return true;
		}
		outer = current.parent();
	}
	false
}

/// The strings in what the body of `class` assigns to `attribute`.
fn class_strings<'a>(class: Node<'_>, contents: &'a str, attribute: &str) -> Option<Vec<&'a str>> {
	let body = class.child_by_field_name("body")?;
	(body.named_children(&mut body.walk())).find_map(|statement| {
		let assignment = statement.python_nth_named_child_matching::<0>("assignment")?;
		let (left, right) = (
			assignment.child_by_field_name("left")?,
			assignment.child_by_field_name("right")?,
		);
		(&contents[left.byte_range()] == attribute).then(|| {
			PreTravel::new(right)
				.filter(|node| node.kind() == "string_content")
				.map(|node| &contents[node.byte_range()])
				.collect()
		})
	})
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

//! Uses of fields, methods and XML ids across the loaded modules, for `textDocument/references`.
//!
//! Nothing indexes uses ahead of time: a request reads the sources of the modules that can see
//! the symbol, skips files that do not mention it, and only parses (and for Python, type-checks)
//! the rest.

use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;

use lasso::Spur;
use rayon::prelude::*;
use tower_lsp_server::ls_types::{CallHierarchyIncomingCall, CallHierarchyItem, Location, SymbolKind};

use crate::backend::{Backend, CallHierarchyData};
use crate::call_graph::CallableId;
use crate::index::{ModuleName, RecordId};
use crate::model::ModelName;
use crate::prelude::*;

use super::{PyCompletions, ThisModel, top_level_stmt};

impl Backend {
	/// The definitions and uses of the field or method `prop` of `model`.
	///
	/// A use is an attribute access on a value of `model` (or of a model related to it by
	/// inheritance), or a string naming it wherever go-to-definition resolves one: `mapped()` and
	/// friends, domains, `@api.depends` paths, `compute=`, `related=`, `create`/`write` values.
	pub fn property_references(&self, path: &Path, model: &str, prop: &str) -> anyhow::Result<Option<Vec<Location>>> {
		let model_key: ModelName = some!(_G(model)).into();
		let mut locations: Vec<Location> = {
			// The guard must be gone before scanning: resolving types populates models too.
			let entry = some!(self.index.models.populate_properties(model_key, &[]));
			let field = (entry.fields.as_ref())
				.and_then(|fields| fields.get(&_G(prop)?))
				.map(|field| vec![field.location.deref().clone().into()]);
			let method = (entry.methods.as_ref())
				.and_then(|methods| methods.get(&_G(prop)?))
				.map(|method| method.locations.iter().map(|loc| loc.deref().clone().into()).collect());
			some!(field.or(method))
		};
		let mut uses = (self.property_uses(model_key, prop).into_iter())
			.map(|use_| use_.location)
			.collect::<Vec<_>>();
		sort_locations(&mut uses);
		uses.dedup();
		locations.extend(uses);
		locations.truncate(self.references_limit(path));
		Ok(Some(locations))
	}

	/// The methods and functions calling the method `method` of `model`, for
	/// `callHierarchy/incomingCalls`.
	pub fn method_incoming_calls(&self, model: &str, method: &str) -> Option<Vec<CallHierarchyIncomingCall>> {
		let model_key: ModelName = _G(model)?.into();
		let mut calls: Vec<CallHierarchyIncomingCall> = vec![];
		for use_ in self.property_uses(model_key, method) {
			let Some(caller) = use_.caller else { continue };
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

	/// Every use of `prop` of `model` in the Python files that can see `model`.
	fn property_uses(&self, model: ModelName, prop: &str) -> Vec<PropertyUse> {
		let owners = self.property_owners(model, prop);
		let family = (owners.iter())
			.flat_map(|&owner| self.model_family(owner))
			.collect::<HashSet<_>>();
		let files = (owners.iter())
			.flat_map(|&owner| self.sources_seeing(self.module_of_model(owner), &["py", "xml"]))
			.collect::<HashSet<_>>();
		scan(&files.into_iter().collect::<Vec<_>>(), |file| {
			let Some(contents) = self.source_text(file) else {
				return vec![];
			};
			if !contents.contains(prop) {
				return vec![];
			}
			if file.extension().is_some_and(|ext| ext == "xml") {
				self.xml_property_uses_in(file, &contents, &family, prop)
			} else {
				self.property_uses_in(file, &contents, &family, prop)
			}
		})
	}

	/// Uses of `prop` on one of `family` in a Python file.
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
		let in_family = |model: Spur| family.contains(&ModelName::from(model));
		let current_path = self.index.path_symbol(file);
		let mut uses = vec![];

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
			let model = (self.index).model_of_range(top, object.byte_range().map_unit(ByteOffset), contents, current_path);
			if !model.is_some_and(|model| in_family(model.into())) {
				continue;
			}
			let called = (node.parent())
				.is_some_and(|call| call.kind() == "call" && call.child_by_field_name("function") == Some(node));
			uses.push(PropertyUse {
				location: location(attribute.byte_range()),
				caller: called.then(|| caller_of(node, &uri, file, contents, &rope)).flatten(),
			});
		}

		// strings naming it, resolved like go-to-definition
		let query = PyCompletions::query();
		let mut cursor = tree_sitter::QueryCursor::new();
		let mut this_model = ThisModel::default();
		let mut matches = cursor.matches(query, root, contents.as_bytes());
		let mut seen = HashSet::new();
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
				for start in names_in(contents, scope, prop) {
					if seen.contains(&start) {
						continue;
					}
					let Some((needle, model)) =
						self.property_at(current_path, root, match_, capture, start, this_model.inner, contents)
					else {
						continue;
					};
					if needle == prop && in_family(model) {
						seen.insert(start);
						uses.push(PropertyUse {
							location: location(start..start + prop.len()),
							caller: None,
						});
					}
				}
			}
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
	fn module_of_model(&self, model: ModelName) -> Option<ModuleName> {
		let path = self.index.models.get(&model)?.base.as_ref()?.0.path.to_path();
		self.index.find_module_of(&path)
	}

	/// `model` and the models it inherits from, directly or not, that have `prop` too: the same
	/// field or method is reached through each of them and the models inheriting from them.
	fn property_owners(&self, model: ModelName, prop: &str) -> Vec<ModelName> {
		let Some(prop) = _G(prop) else {
			return vec![model];
		};
		let mut owners = vec![model];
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
				let has_prop = self
					.index
					.models
					.populate_properties(ancestor, &[])
					.is_some_and(|entry| {
						entry.fields.as_ref().is_some_and(|fields| fields.contains_key(&prop))
							|| entry
								.methods
								.as_ref()
								.is_some_and(|methods| methods.contains_key(&prop))
					});
				if has_prop {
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
	fn source_text(&self, file: &Path) -> Option<String> {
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
		} else if (path.extension().and_then(|ext| ext.to_str())).is_some_and(|ext| extensions.contains(&ext)) {
			out.push(path);
		}
	}
}

fn sort_locations(locations: &mut [Location]) {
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
fn scan<T: Send>(files: &[PathBuf], f: impl Fn(&Path) -> Vec<T> + Sync) -> Vec<T> {
	let next = std::sync::atomic::AtomicUsize::new(0);
	let threads = std::thread::available_parallelism()
		.map_or(4, |n| n.get())
		.min(files.len())
		.max(1);
	std::thread::scope(|scope| {
		let workers = (0..threads)
			.map(|_| {
				scope.spawn(|| {
					let mut found = vec![];
					while let Some(file) = files.get(next.fetch_add(1, Relaxed)) {
						found.extend(f(file));
					}
					found
				})
			})
			.collect::<Vec<_>>();
		(workers.into_iter())
			.flat_map(|worker| worker.join().unwrap_or_default())
			.collect()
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

/// A use of a field or method; `caller` is set on calls of a method.
pub(crate) struct PropertyUse {
	pub location: Location,
	pub caller: Option<CallHierarchyItem>,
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

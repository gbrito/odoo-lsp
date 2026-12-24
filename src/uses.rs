//! `odoo-lsp/uses`: every place that holds a name, sorted by what is known of it.
//!
//! `textDocument/references` lists what resolves to the symbol, and says nothing of the places
//! whose model cannot be inferred: a dict of values, SQL, a record of unknown origin. A client
//! that must not miss a use has to search the text as well, and then cannot tell those places
//! from the ones that belong to another model. This request answers with all three.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tower_lsp_server::ls_types::{Location, ReferenceContext, ReferenceParams, TextDocumentPositionParams};

use futures::StreamExt;
use futures::stream::FuturesUnordered;

use crate::await_did_open_document;
use crate::backend::Backend;
use crate::index::ModuleName;
use crate::model::ModelName;
use crate::prelude::*;
use crate::python::references::{
	Belongs, PropertyUse, Search, defines, each_once, is_code, names_in, places_of_model, sort_locations, string_around,
};
use crate::utils::strict_canonicalize;

/// How long the files are read for if the client does not say.
const DEFAULT_BUDGET: Duration = Duration::from_secs(20);

#[derive(Debug, Deserialize)]
pub struct UsesParams {
	#[serde(flatten)]
	pub at: TextDocumentPositionParams,
	/// Folders read first, and the only ones whose unresolved places are listed.
	#[serde(default)]
	pub first: Vec<Uri>,
	/// Milliseconds after which files are left unread.
	pub budget: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct SettledParams {}

#[derive(Debug, Default, Serialize)]
pub struct Uses {
	/// `property`, `model`, or `other` for what is only known by where it is used.
	pub kind: &'static str,
	pub model: Option<String>,
	pub name: Option<String>,
	pub definitions: Vec<Location>,
	/// What resolves to the symbol.
	pub uses: Vec<Location>,
	/// What holds the name, but not on a known model.
	pub possible: Vec<Location>,
	/// How often other models that have such a field or method are used, by model.
	pub elsewhere: BTreeMap<String, usize>,
	/// How often the name is in modules that do not depend on the one defining it.
	pub unrelated: usize,
	/// How often the name is a word of a text.
	pub words: usize,
	/// Files in [`UsesParams::first`] not read within the budget.
	pub unread: usize,
	/// The other ones.
	pub unread_elsewhere: usize,
}

/// What is at a position.
pub(crate) enum SymbolAt {
	Property {
		model: String,
		name: String,
	},
	Model(ModelName),
	/// Anything else, by where it is used.
	Locations(Vec<Location>),
}

impl SymbolAt {
	pub(crate) fn property(model: &str, name: &str) -> Self {
		Self::Property {
			model: model.to_string(),
			name: name.to_string(),
		}
	}
}

/// The places `locations` lists, as a symbol.
pub(crate) fn located(locations: anyhow::Result<Option<Vec<Location>>>) -> anyhow::Result<Option<SymbolAt>> {
	Ok(locations?.map(SymbolAt::Locations))
}

impl Backend {
	/// What `textDocument/references` answers for `symbol`.
	pub(crate) fn symbol_references(
		&self,
		path: &Path,
		symbol: Option<SymbolAt>,
	) -> anyhow::Result<Option<Vec<Location>>> {
		match some!(symbol) {
			SymbolAt::Property { model, name } => self.property_references(path, &model, &name),
			SymbolAt::Model(model) => self.model_references(path, &model),
			SymbolAt::Locations(locations) => Ok(Some(locations)),
		}
	}

	/// `odoo-lsp/settled`: answers when what the client said of its documents has been handled, with
	/// false if that is still going on after a while.
	pub async fn settled(&self, _: SettledParams) -> tower_lsp_server::jsonrpc::Result<bool> {
		Ok(self.changes.settled().await)
	}

	pub async fn uses(&self, params: UsesParams) -> tower_lsp_server::jsonrpc::Result<Option<Uses>> {
		self.root_setup.wait(loc!()).await;
		self.changes.settled().await;
		// a base class in a file that is not open may have changed
		self.index.forget_class_types();
		let until = Instant::now() + params.budget.map_or(DEFAULT_BUDGET, Duration::from_millis);
		let at = params.at;
		let uri = at.text_document.uri.clone();
		let file = some!(uri.to_file_path()).into_owned();
		let first = (params.first.iter())
			// as the roots are
			.filter_map(|uri| strict_canonicalize(uri.to_file_path()?).ok())
			.collect::<Vec<_>>();
		if let Some(module) = self.index.find_module_of(&file) {
			self.load_dependents_in(module, &first).await;
		}
		await_did_open_document!(self, uri.path().as_str());

		// The document must be released: finding uses reads the other open documents.
		let Some(rope) = self
			.documents
			.get(uri.path().as_str())
			.map(|document| document.rope.clone())
		else {
			return Ok(None);
		};
		let symbol = match file.extension().and_then(|ext| ext.to_str()) {
			Some("py") => self.python_symbol_at(&uri, at.position, rope.slice(..)),
			Some("xml") => self.xml_symbol_at(&uri, at.position, rope.slice(..)),
			Some("js") => located(self.js_references(
				ReferenceParams {
					text_document_position: at,
					work_done_progress_params: Default::default(),
					partial_result_params: Default::default(),
					context: ReferenceContext {
						include_declaration: true,
					},
				},
				rope.slice(..),
			)),
			_ => return Ok(None),
		};
		let symbol = match symbol {
			Ok(symbol) => some!(symbol),
			Err(err) => {
				warn!("{err}");
				return Ok(None);
			}
		};
		let owner = match &symbol {
			SymbolAt::Property { model, name } => (self.property_owners(some!(_G(model)).into(), name).into_iter())
				.find_map(|owner| self.module_of_model(owner)),
			SymbolAt::Model(model) => self.module_of_model(*model),
			SymbolAt::Locations(_) => None,
		};
		if let Some(owner) = owner {
			self.load_dependents_in(owner, &first).await;
		}
		let search = Search::new(first, until);
		Ok(match symbol {
			SymbolAt::Property { model, name } => self.uses_of_property(&model, &name, &search),
			SymbolAt::Model(model) => Some(self.uses_of_model(model, &search)),
			SymbolAt::Locations(uses) => Some(Uses {
				kind: "other",
				uses,
				..Default::default()
			}),
		})
	}

	/// Loads the modules in `folders` that depend on `module`: a file only pulls in what its own
	/// module depends on, and what uses a field may be in another one.
	async fn load_dependents_in(&self, module: ModuleName, folders: &[PathBuf]) {
		let inside = |module: ModuleName| {
			(self.index.module_dir(module)).is_some_and(|dir| folders.iter().any(|folder| dir.starts_with(folder)))
		};
		let mut loading = (self.index.discover_dependents_of(module).into_iter())
			.filter(|&dependent| inside(dependent))
			.map(|dependent| self.index.load_module(dependent))
			.collect::<FuturesUnordered<_>>();
		while loading.next().await.is_some() {}
	}

	fn uses_of_property(&self, model: &str, name: &str, search: &Search) -> Option<Uses> {
		let model_key: ModelName = _G(model)?.into();
		let mut definitions = self.property_definitions(model_key, name)?;
		// what was indexed may have moved since
		definitions.retain(|definition| self.still_defines(definition, name));
		let (found, unread) = self.property_uses(model_key, name, search);
		let mut uses = Uses::sorted("property", definitions, found);
		uses.count_unread(&unread, search);
		uses.model = Some(model.to_string());
		uses.name = Some(name.to_string());
		let (unrelated, unread) = self.unrelated_names(&self.property_owners(model_key, name), name, search);
		uses.unrelated = unrelated;
		uses.count_unread(&unread, search);
		Some(uses)
	}

	/// Whether `name` is still at `definition`, as far as can be told.
	fn still_defines(&self, definition: &Location, name: &str) -> bool {
		let Some(file) = definition.uri.to_file_path() else {
			return true;
		};
		let Some(text) = self.source_text(&file) else {
			return file.exists();
		};
		let line = (text.lines().nth(definition.range.start.line as usize)).unwrap_or_default();
		let line = line.trim_start();
		let line = line.strip_prefix("async ").unwrap_or(line).trim_start();
		let line = line.strip_prefix("def ").unwrap_or(line).trim_start();
		names_in(line, 0..line.len(), name).first() == Some(&0)
	}

	/// Where `model` is named: as a whole string, element text or attribute, or in the id of its
	/// `ir.model` record. Its table is in every file it is in, whatever the module depends on.
	fn uses_of_model(&self, model: ModelName, search: &Search) -> Uses {
		let name = _R(model);
		let table = name.replace('.', "_");
		let record = format!("model_{table}");
		let mut files = self.files_seeing(&[model], search);
		files.extend(search.files.iter().cloned());
		let files = each_once(files);
		let (found, unread) = search.scan(&files, |file| {
			let Some(contents) = self.source_text(file) else {
				return Some(vec![]);
			};
			if ![name, &table].iter().any(|needle| contents.contains(*needle)) {
				return Some(vec![]);
			}
			let uri = Uri::from_file_path(file)?;
			let rope = Rope::from_str(&contents);
			let place = |start: usize, needle: &str, belongs: Belongs| PropertyUse {
				location: Location {
					uri: uri.clone(),
					range: rope_conv((start..start + needle.len()).map_unit(ByteOffset), rope.slice(..)),
				},
				caller: None,
				belongs,
				defines: false,
			};
			let named = places_of_model(&contents, name).map(|(start, quoted)| {
				let belongs = if quoted { Belongs::Symbol } else { Belongs::Unknown };
				place(start, name, belongs)
			});
			let records = (names_in(&contents, 0..contents.len(), &record).into_iter())
				.map(|start| place(start, &record, Belongs::Symbol));
			let tables = (self.places_of_table(file, &contents, &table).into_iter())
				.map(|(start, belongs)| place(start, &table, belongs));
			let mut found = named.chain(records).chain(tables).collect::<Vec<_>>();
			found.retain(|place| {
				let start: ByteOffset = rope_conv(place.location.range.start, rope.slice(..));
				!in_comment(file, &contents, start.0)
			});
			Some(found)
		});
		let definitions = (self.index.models.get(&model))
			.and_then(|entry| Some(entry.base.as_ref()?.0.clone().into()))
			.into_iter()
			.collect();
		let mut uses = Uses::sorted("model", definitions, found);
		uses.count_unread(&unread, search);
		// only what is outside the client's code is not listed
		uses.possible
			.retain(|location| (location.uri.to_file_path()).is_some_and(|file| search.covers(&file)));
		uses.model = Some(name.to_string());
		uses
	}

	/// Where the table `name` is in the strings of a Python file or in an SQL one: in a query, or as
	/// all of a string. That may be a module of the same name as well.
	fn places_of_table(&self, file: &Path, contents: &str, name: &str) -> Vec<(usize, Belongs)> {
		let names = names_in(contents, 0..contents.len(), name);
		let extension = file.extension().and_then(|ext| ext.to_str());
		if names.is_empty() || extension == Some("sql") {
			return names.into_iter().map(|start| (start, Belongs::Unknown)).collect();
		}
		if extension != Some("py") {
			return vec![];
		}
		let Ok(ast) = crate::index::parse_python(contents) else {
			return names.into_iter().map(|start| (start, Belongs::Unknown)).collect();
		};
		let is_module = _G(name).is_some_and(|module| self.index.module_dir(module.into()).is_some());
		(names.into_iter())
			.filter_map(|start| {
				let string = string_around(ast.root_node(), start..start + name.len())?;
				let text = &contents[string.byte_range()];
				let alone = matches!(contents[..start].chars().next_back(), Some('"' | '\''))
					&& matches!(contents[start + name.len()..].chars().next(), Some('"' | '\'' | '.'));
				let is_table = if alone { !is_module } else { is_code(text) };
				Some((start, if is_table { Belongs::Unknown } else { Belongs::Word }))
			})
			.collect()
	}

	/// How often `name` is in the files of [`Search::files`] that cannot see `owners`, and which
	/// of these were not read.
	fn unrelated_names(&self, owners: &[ModelName], name: &str, search: &Search) -> (usize, Vec<PathBuf>) {
		let seeing = self.files_seeing(owners, search).into_iter().collect::<HashSet<_>>();
		let files = (search.files.iter())
			.filter(|file| !seeing.contains(*file))
			.cloned()
			.collect::<Vec<_>>();
		let (counts, unread) = search.scan(&files, |file| {
			let contents = self.source_text(file).unwrap_or_default();
			Some(vec![names_in(&contents, 0..contents.len(), name).len()])
		});
		(counts.into_iter().sum(), unread)
	}
}

impl Uses {
	fn count_unread(&mut self, unread: &[PathBuf], search: &Search) {
		let first = unread.iter().filter(|file| search.covers(file)).count();
		self.unread += first;
		self.unread_elsewhere += unread.len() - first;
	}

	fn sorted(kind: &'static str, mut definitions: Vec<Location>, found: Vec<PropertyUse>) -> Self {
		let mut uses = Self {
			kind,
			..Default::default()
		};
		for PropertyUse {
			location,
			belongs,
			defines: is_definition,
			..
		} in found
		{
			let is_known = definitions.iter().any(|definition| defines(definition, &location));
			match belongs {
				// one that was not there when the file was indexed
				Belongs::Symbol if is_definition && !is_known => definitions.push(location),
				Belongs::Symbol if is_definition => {}
				// `BaseModel`, which is no model
				Belongs::Unknown if is_definition && is_known => {}
				Belongs::Symbol => uses.uses.push(location),
				Belongs::Unknown => uses.possible.push(location),
				Belongs::Model(model) => *uses.elsewhere.entry(_R(model).to_string()).or_default() += 1,
				Belongs::Word => uses.words += 1,
			}
		}
		for locations in [&mut uses.uses, &mut uses.possible] {
			sort_locations(locations);
			locations.dedup();
		}
		sort_locations(&mut definitions);
		definitions.dedup();
		uses.definitions = definitions;
		uses
	}
}

/// Whether `start` of `contents`, the text of `file`, is in a comment. Python's own are told by
/// its parser: a `#` may be in a string.
pub(crate) fn in_comment(file: &Path, contents: &str, start: usize) -> bool {
	let before = &contents[..start];
	let line = before.rsplit('\n').next().unwrap_or_default().trim_start();
	match file.extension().and_then(|ext| ext.to_str()) {
		Some("xml") => before.rfind("<!--") > before.rfind("-->"),
		Some("js") => {
			line.starts_with("//") || (line.starts_with('*') || line.starts_with("/*")) && !line.contains("*/")
		}
		Some("py") => line.starts_with('#'),
		_ => false,
	}
}

/// Whether `name` at `start` of `contents` reads as a name rather than a word of a sentence.
pub(crate) fn reads_as_name(contents: &str, start: usize, name: &str) -> bool {
	let before = contents[..start].chars().next_back();
	let after = contents[start + name.len()..].chars().next();
	name.contains('_')
		|| matches!(before, Some('"' | '\'' | '.'))
		|| matches!(after, Some('"' | '\'' | '.' | ':' | '('))
}

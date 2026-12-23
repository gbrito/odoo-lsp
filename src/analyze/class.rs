//! What is known of `self` in a class that is no model: a test case, a controller.
//!
//! Tests keep their records on the class (`cls.partner = cls.env["res.partner"].create(..)` in
//! `setUpClass`, often that of a base class in another file) and make more with helper methods.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;

use super::*;

/// What is asked of a class, in the text of the file it is in.
type InClass<'a> = dyn Fn(Node<'_>, &str, Option<PathSymbol>) -> Option<TypeId> + 'a;

/// How many base classes, or files a name is imported through, are followed.
const MAX_DEPTH: usize = 8;

/// The class `node` stands for: one that is no model, `node` being the first parameter (`self`
/// or `cls`) of the method it is in.
pub(super) fn plain_class_of_self<'node>(node: Node<'node>, contents: &str) -> Option<Node<'node>> {
	if node.kind() != "identifier" {
		return None;
	}
	let mut method = node.parent()?;
	while !(method.kind() == "function_definition" && is_method_of_class(method)) {
		method = method.parent()?;
	}
	let self_param = dig!(method, :parameters.identifier)?;
	if contents[self_param.byte_range()] != contents[node.byte_range()] {
		return None;
	}
	let mut class = method.parent()?;
	while class.kind() != "class_definition" {
		class = class.parent()?;
	}
	model_name_of_class(class, contents).is_none().then_some(class)
}

fn root_of(mut node: Node<'_>) -> Node<'_> {
	while let Some(parent) = node.parent() {
		node = parent;
	}
	node
}

fn class_named<'node>(root: Node<'node>, contents: &str, name: &str) -> Option<Node<'node>> {
	(root.named_children(&mut root.walk()))
		.filter_map(|node| match node.kind() {
			"decorated_definition" => node.child_by_field_name("definition"),
			_ => Some(node),
		})
		.find(|node| {
			node.kind() == "class_definition"
				&& (node.child_by_field_name("name")).is_some_and(|it| &contents[it.byte_range()] == name)
		})
}

/// The methods of a class, with whether each is a property.
fn methods_of<'node>(class: Node<'node>, contents: &str) -> Vec<(Node<'node>, bool)> {
	let Some(body) = class.child_by_field_name("body") else {
		return vec![];
	};
	(body.named_children(&mut body.walk()))
		.filter_map(|node| match node.kind() {
			"function_definition" => Some((node, false)),
			"decorated_definition" => {
				let method =
					(node.child_by_field_name("definition")).filter(|it| it.kind() == "function_definition")?;
				let property = (node.named_children(&mut node.walk()))
					.any(|it| it.kind() == "decorator" && contents[it.byte_range()].trim_end().ends_with("property"));
				Some((method, property))
			}
			_ => None,
		})
		.collect()
}

impl Index {
	/// The type of `self.attr` in `class`, which is no model: that of what one of its methods, or
	/// of its base classes', assigns to it.
	pub(super) fn plain_class_attribute(
		&self,
		class: Node<'_>,
		contents: &str,
		path: Option<PathSymbol>,
		attr: &str,
	) -> Option<TypeId> {
		if attr == "env" {
			return Some(_T!(Type::Env));
		}
		self.in_class_or_bases(class, contents, path, MAX_DEPTH, &|class, contents, path| {
			self.once_per_class(class, contents, path, attr, || {
				self.assigned_in_class(class, contents, path, attr)
			})
		})
	}

	/// The return type of `self.method()` in `class`, which is no model.
	pub(super) fn plain_class_method_rtype(
		&self,
		class: Node<'_>,
		contents: &str,
		path: Option<PathSymbol>,
		method: &str,
	) -> Option<TypeId> {
		self.in_class_or_bases(class, contents, path, MAX_DEPTH, &|class, contents, path| {
			let (node, _) = (methods_of(class, contents).into_iter()).find(|(node, _)| {
				(node.child_by_field_name("name")).is_some_and(|it| &contents[it.byte_range()] == method)
			})?;
			self.once_per_class(class, contents, path, &format!("{method}()"), || {
				self.returned_by(node, contents, path)
			})
		})
	}

	/// The first answer of `find` for `class` or, in order, its base classes that are found.
	fn in_class_or_bases(
		&self,
		class: Node<'_>,
		contents: &str,
		path: Option<PathSymbol>,
		depth: usize,
		find: &InClass<'_>,
	) -> Option<TypeId> {
		if let Some(found) = find(class, contents, path) {
			return Some(found);
		}
		let depth = depth.checked_sub(1)?;
		let bases = class.child_by_field_name("superclasses")?;
		(bases.named_children(&mut bases.walk()))
			.filter(|base| matches!(base.kind(), "identifier" | "attribute"))
			.find_map(|base| {
				self.with_class(
					root_of(class),
					contents,
					path,
					&contents[base.byte_range()],
					depth,
					&|base, contents, path| self.in_class_or_bases(base, contents, path, depth, find),
				)
			})
	}

	/// Calls `then` with the class `name` refers to in a file: one of its own or an imported one.
	fn with_class(
		&self,
		root: Node<'_>,
		contents: &str,
		path: Option<PathSymbol>,
		name: &str,
		depth: usize,
		then: &InClass<'_>,
	) -> Option<TypeId> {
		if let Some(class) = class_named(root, contents, name) {
			return then(class, contents, path);
		}
		let depth = depth.checked_sub(1)?;
		let (file, name) = self.import_of(root, contents, path, name)?;
		let source = self.parsed_file(&file)?;
		let path = self.path_symbol(&file);
		let contents = String::from(&source.rope);
		self.with_class(source.tree.root_node(), &contents, path, &name, depth, then)
	}

	/// The file `name` (`Class` or `module.Class`) is imported from, and what it is called there.
	fn import_of(
		&self,
		root: Node<'_>,
		contents: &str,
		path: Option<PathSymbol>,
		name: &str,
	) -> Option<(PathBuf, String)> {
		let (local, member) = match name.split_once('.') {
			Some((local, member)) => (local, Some(member)),
			None => (name, None),
		};
		for statement in root.named_children(&mut root.walk()) {
			if statement.kind() != "import_from_statement" {
				continue;
			}
			let Some(module) = statement.child_by_field_name("module_name") else {
				continue;
			};
			let module = &contents[module.byte_range()];
			for import in statement.children_by_field_name("name", &mut statement.walk()) {
				let imported = import.child_by_field_name("name").unwrap_or(import);
				let alias = import.child_by_field_name("alias").unwrap_or(import);
				if &contents[alias.byte_range()] != local {
					continue;
				}
				let imported = &contents[imported.byte_range()];
				return match member {
					Some(member) => {
						let dot = if module.ends_with('.') { "" } else { "." };
						Some((
							self.module_file(&format!("{module}{dot}{imported}"), path)?,
							member.to_string(),
						))
					}
					None => Some((self.module_file(module, path)?, imported.to_string())),
				};
			}
		}
		None
	}

	/// The file of the Python module `module`, which may be relative to `path`.
	fn module_file(&self, module: &str, path: Option<PathSymbol>) -> Option<PathBuf> {
		let name = module.trim_start_matches('.');
		let mut dir = match module.len() - name.len() {
			0 => {
				if let Some(file) = self.resolve_py_module(module) {
					return Some(file);
				}
				let mut parts = name.strip_prefix("odoo.addons.")?.split('.');
				let mut dir = self.module_dir(_G(parts.next()?)?.into())?;
				dir.extend(parts);
				return Some(dir.join("__init__.py")).filter(|file| file.is_file());
			}
			up => {
				let mut dir = path?.to_path();
				for _ in 0..up {
					dir.pop();
				}
				dir
			}
		};
		dir.extend(name.split('.').filter(|part| !part.is_empty()));
		[dir.with_extension("py"), dir.join("__init__.py")]
			.into_iter()
			.find(|file| file.is_file())
	}

	pub(crate) fn module_dir(&self, module: crate::index::ModuleName) -> Option<PathBuf> {
		(self.roots.iter()).find_map(|root| Some(root.key().join(root.get(&module)?.path.as_str())))
	}

	fn class_key(&self, class: &str, path: Option<PathSymbol>, what: &str) -> u64 {
		let mut hasher = DefaultHasher::new();
		class.hash(&mut hasher);
		path.hash(&mut hasher);
		what.hash(&mut hasher);
		self.class_types_age.load(Relaxed).hash(&mut hasher);
		hasher.finish()
	}

	/// The type of `what` on `object` if that is the `self` of the method `scope` is of, and it has
	/// been worked out before. Saves looking for the class, which is slow in a long file.
	pub(super) fn known_on_self(&self, object: Node<'_>, what: &str, scope: &Scope, contents: &str) -> Option<TypeId> {
		let own = scope.own_method.as_ref()?;
		let place = object.byte_range();
		if object.kind() != "identifier"
			|| contents[place.clone()] != *own.self_param
			|| !(own.method.start <= place.start && place.end <= own.method.end)
		{
			return None;
		}
		(self.class_types).get(&self.class_key(contents.get(own.class.clone())?, scope.current_path, what))?
	}

	/// `find`, remembered for as long as the text of `class` is the same.
	fn once_per_class(
		&self,
		class: Node<'_>,
		contents: &str,
		path: Option<PathSymbol>,
		what: &str,
		find: impl FnOnce() -> Option<TypeId>,
	) -> Option<TypeId> {
		let key = self.class_key(&contents[class.byte_range()], path, what);
		if let Some(known) = self.class_types.get(&key) {
			return known;
		}
		// `self.a = self.a or ..`
		let _evaluating = Evaluating::enter(Callable::Attribute(key))?;
		let found = find();
		self.class_types.insert(key, found);
		found
	}

	fn assigned_in_class(
		&self,
		class: Node<'_>,
		contents: &str,
		path: Option<PathSymbol>,
		attr: &str,
	) -> Option<TypeId> {
		let base_scope = self.scope_of_file(class, contents, path);
		for (method, property) in methods_of(class, contents) {
			if property && (method.child_by_field_name("name")).is_some_and(|name| &contents[name.byte_range()] == attr)
			{
				return self.returned_by(method, contents, path);
			}
			if !contents[method.byte_range()].contains(attr) {
				continue;
			}
			let Some(self_param) = dig!(method, :parameters.identifier) else {
				continue;
			};
			let is_target = |node: Node| {
				node.kind() == "attribute"
					&& (node.child_by_field_name("object"))
						.is_some_and(|it| contents[it.byte_range()] == contents[self_param.byte_range()])
					&& (node.child_by_field_name("attribute")).is_some_and(|it| &contents[it.byte_range()] == attr)
			};
			for assignment in PreTravel::new(method).filter(|node| node.kind() == "assignment") {
				let (Some(left), Some(mut right)) = (
					assignment.child_by_field_name("left"),
					assignment.child_by_field_name("right"),
				) else {
					continue;
				};
				let nth = match left.kind() {
					"pattern_list" | "tuple_pattern" => {
						match left.named_children(&mut left.walk()).position(is_target) {
							Some(nth) => Some(nth),
							None => continue,
						}
					}
					_ if is_target(left) => None,
					_ => continue,
				};
				// self.a = self.b = ..
				while right.kind() == "assignment"
					&& let Some(next) = right.child_by_field_name("right")
				{
					right = next;
				}
				let (orig_scope, scope) = Self::walk_scope(method, Some(base_scope.clone()), |scope, node| {
					self.build_scope(scope, node, assignment.start_byte(), contents)
				});
				let scope = scope.unwrap_or(orig_scope);
				let Some(tid) = self.type_of(right, &scope, contents) else {
					continue;
				};
				let tid = match nth {
					None => Some(tid),
					Some(nth) => match _TR!(tid) {
						Type::Tuple(items) => items.get(nth).copied(),
						_ => self.type_of_iterable(tid),
					},
				};
				if tid.is_some_and(|tid| !matches!(_TR!(tid), Type::Value | Type::None)) {
					return tid;
				}
			}
		}
		None
	}

	/// The type of what `method` returns.
	fn returned_by(&self, method: Node<'_>, contents: &str, path: Option<PathSymbol>) -> Option<TypeId> {
		let mut returned = vec![];
		let scope = self.scope_of_file(method, contents, path);
		let offset = method.end_byte();
		_ = Self::walk_scope(method, Some(scope), |scope, node| {
			let entered = (self.build_scope(scope, node, offset, contents)).map_break(|_| None::<()>)?;
			if node.kind() == "return_statement"
				&& let Some(value) = node.python_nth_named_child::<0>()
				&& let Some(tid) = self.type_of(value, scope, contents)
			{
				returned.push(match self.try_resolve_model(_TR!(tid), scope) {
					Some(model) => _T!(Type::Model(_R(model).into())),
					None => tid,
				});
			}
			ControlFlow::Continue(entered)
		});
		type_cache().union(returned)
	}

	fn scope_of_file(&self, node: Node<'_>, contents: &str, path: Option<PathSymbol>) -> Scope {
		let mut scope = Scope::default();
		scope.current_path = path;
		scope.imports = Some(self.imports_of(node, contents));
		scope
	}

	/// What the file `node` is in imports.
	pub(super) fn imports_of(&self, node: Node<'_>, contents: &str) -> Arc<ImportMap> {
		let mut hasher = DefaultHasher::new();
		contents.hash(&mut hasher);
		let key = hasher.finish();
		if let Some(known) = self.imports.get(&key) {
			return known;
		}
		let imports = Arc::new(parse_imports(root_of(node), contents));
		self.imports.insert(key, imports.clone());
		imports
	}

	/// `path` parsed, from the cache if it has not changed since.
	pub(super) fn parsed_file(&self, path: &std::path::Path) -> Option<Arc<crate::index::AstCacheItem>> {
		let stamp = std::fs::metadata(path)
			.ok()
			.map(|meta| (meta.modified().ok(), meta.len()));
		if let Some(cached) = self.ast_cache.get(&path.to_path_buf())
			&& cached.stamp == stamp
		{
			return Some(cached);
		}
		let contents = test_utils::fs::read_to_string(path).ok()?;
		let parsed = Arc::new(crate::index::AstCacheItem {
			tree: python_parser().parse(contents.as_bytes(), None)?,
			rope: Rope::from_str(&contents),
			stamp,
		});
		self.ast_cache.insert(path.to_path_buf(), parsed.clone());
		Some(parsed)
	}
}

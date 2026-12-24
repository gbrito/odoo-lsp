//! Methods related to type analysis. The two most important methods are
//! [`Index::model_of_range`] and [`Index::type_of`].

use core::borrow::Borrow;
use std::{
	cell::RefCell,
	fmt::{Debug, Write},
	ops::ControlFlow,
	sync::{Arc, OnceLock},
};

use dashmap::DashMap;
use fomat_macros::fomat;
use lasso::Spur;
use ropey::Rope;
use tracing::{instrument, trace};
use tree_sitter::{Node, QueryCursor, StreamingIterator};

use crate::prelude::*;
use crate::{
	ImStr, dig, format_loc,
	index::{_G, _I, _R, Index, Symbol},
	model::{Method, ModelName, PropertyInfo},
	prelude::PathSymbol,
	test_utils,
	utils::{ByteOffset, ByteRange, PreTravel, RangeExt, TryResultExt, python_parser, rope_conv},
};
use ts_macros::query;

pub use scope::{ImportInfo, ImportMap, Scope};

pub fn type_cache() -> &'static TypeCache {
	static CACHE: OnceLock<TypeCache> = OnceLock::new();
	CACHE.get_or_init(TypeCache::default)
}

macro_rules! _T {
	(@ $builtin:expr) => {
		$crate::analyze::type_cache().get_or_intern(Type::PyBuiltin($builtin.into()))
	};
	($model:literal) => {
		$crate::analyze::type_cache().get_or_intern(Type::Model($model.into()))
	};
	($expr:expr) => {
		$crate::analyze::type_cache().get_or_intern($expr)
	};
}

macro_rules! _TR {
	($expr:expr) => {
		$crate::analyze::type_cache().resolve($expr)
	};
}

mod class;
mod scope;
/// A method or function whose return type is worked out.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Callable {
	Method(Spur, Symbol<Method>),
	Function(PathSymbol, Symbol<crate::model::Function>),
	/// An attribute or method of a class that is no model, by its hash.
	Attribute(u64),
}

thread_local! {
	static EVALUATING: RefCell<Vec<Callable>> = const { RefCell::new(vec![]) };
}

/// Held while the current thread works out the return type of a [`Callable`], which stops at one
/// that calls itself. Threads do not see one another's: were a callable another thread is busy
/// with taken for one that calls itself, answers would depend on which came first.
struct Evaluating;

impl Evaluating {
	/// How many may lead to one another: each takes its part of the stack.
	const MAX_NESTED: usize = 100;

	fn enter(callable: Callable) -> Option<Self> {
		EVALUATING.with_borrow_mut(|evaluating| {
			if evaluating.len() >= Self::MAX_NESTED || evaluating.contains(&callable) {
				return None;
			}
			evaluating.push(callable);
			Some(Self)
		})
	}
}

impl Drop for Evaluating {
	fn drop(&mut self) {
		EVALUATING.with_borrow_mut(|evaluating| _ = evaluating.pop());
	}
}

pub static FORM_METHODS: phf::Set<&str> = phf::phf_set!("new", "edit", "save");

/// Describes an attribute of the Odoo Environment (odoo.api.Environment).
#[derive(Debug, Clone, Copy)]
pub struct EnvAttribute {
	/// The attribute name (e.g., "user", "company")
	pub name: &'static str,
	/// The type as displayed in hover (e.g., "res.users", "int", "bool")
	pub type_display: &'static str,
	/// If this attribute returns a model, the model name (for go-to-definition)
	pub model: Option<&'static str>,
	/// The LSP completion item kind
	pub kind: EnvAttrKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvAttrKind {
	/// A model recordset (e.g., user, company)
	Model,
	/// A method/function (e.g., ref)
	Method,
	/// A simple property (e.g., uid, lang, su)
	Property,
}

/// All known attributes of odoo.api.Environment
pub static ENV_ATTRIBUTES: &[EnvAttribute] = &[
	EnvAttribute {
		name: "user",
		type_display: "res.users",
		model: Some("res.users"),
		kind: EnvAttrKind::Model,
	},
	EnvAttribute {
		name: "company",
		type_display: "res.company",
		model: Some("res.company"),
		kind: EnvAttrKind::Model,
	},
	EnvAttribute {
		name: "companies",
		type_display: "res.company",
		model: Some("res.company"),
		kind: EnvAttrKind::Model,
	},
	EnvAttribute {
		name: "uid",
		type_display: "int",
		model: None,
		kind: EnvAttrKind::Property,
	},
	EnvAttribute {
		name: "lang",
		type_display: "str | None",
		model: None,
		kind: EnvAttrKind::Property,
	},
	EnvAttribute {
		name: "su",
		type_display: "bool",
		model: None,
		kind: EnvAttrKind::Property,
	},
	EnvAttribute {
		name: "cr",
		type_display: "Cursor",
		model: None,
		kind: EnvAttrKind::Property,
	},
	EnvAttribute {
		name: "context",
		type_display: "dict",
		model: None,
		kind: EnvAttrKind::Property,
	},
	EnvAttribute {
		name: "ref",
		type_display: "fn(xml_id) -> record",
		model: None,
		kind: EnvAttrKind::Method,
	},
];

/// The subset of types that may resolve to a model.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Type {
	Env,
	/// \*.env.ref()
	RefFn,
	/// Functions that return another model, regardless of input.
	ModelFn(ImStr),
	Model(ImStr),
	Super,
	Method(ModelName, ImStr),
	/// Module-level function reference (file path, function name).
	Function(PathSymbol, Symbol<crate::model::Function>),
	/// To hardcode some methods, such as dict.items()
	PythonMethod(TypeId, ImStr),
	/// `odoo.http.request`
	HttpRequest,
	Dict(TypeId, TypeId),
	/// A bag of enumerated properties and their types
	DictBag(Properties),
	/// Equivalent to Value, but may have a better semantic name
	PyBuiltin(ImStr),
	List(ListElement),
	Tuple(Vec<TypeId>),
	Iterable(Option<TypeId>),
	/// Union of multiple possible types (e.g., `X | Y`, `Optional[X]` = `X | None`).
	/// Invariant: len >= 2 (single-element "unions" are simplified to the element itself).
	/// Always flattened and deduplicated.
	Union(Vec<TypeId>),
	/// Python's None type.
	None,
	/// Can never be resolved, useful for non-model bindings.
	Value,
}

impl Type {
	#[inline]
	fn is_dictlike(&self) -> bool {
		matches!(self, Type::Dict(..) | Type::DictBag(..))
	}
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub enum ListElement {
	Vacant,
	Occupied(TypeId),
}

impl Debug for ListElement {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Vacant => f.write_str("..."),
			Self::Occupied(inner) => inner.fmt(f),
		}
	}
}

impl From<ListElement> for Option<TypeId> {
	#[inline]
	fn from(value: ListElement) -> Self {
		match value {
			ListElement::Vacant => None,
			ListElement::Occupied(inner) => Some(inner),
		}
	}
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub enum DictKey {
	String(ImStr),
	Type(TypeId),
}

impl Debug for DictKey {
	#[inline]
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::String(key) => key.fmt(f),
			Self::Type(key) => key.fmt(f),
		}
	}
}

#[derive(Clone, Debug)]
pub enum FunctionParam {
	Param(ImStr),
	/// `(positional_separator)`, a single slash `/`
	PosEnd,
	/// `(keyword_separator)` or `(list_splat_pattern)`
	/// a star `*` optionally followed by a catch-all argument
	EitherEnd(Option<ImStr>),
	/// `(default_parameter)`
	Named(ImStr),
	Kwargs(ImStr),
}

impl core::fmt::Display for FunctionParam {
	fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			FunctionParam::Param(param) => f.write_str(param),
			FunctionParam::PosEnd => f.write_char('/'),
			FunctionParam::EitherEnd(None) => f.write_char('*'),
			FunctionParam::EitherEnd(Some(param)) => write!(f, "*{param}"),
			FunctionParam::Named(param) => write!(f, "{param}=..."),
			FunctionParam::Kwargs(param) => write!(f, "**{param}"),
		}
	}
}

#[derive(Default)]
pub struct TypeCache {
	types: boxcar::Vec<Type>,
	ids: DashMap<Type, TypeId>,
}

#[derive(Debug)]
enum PrepareCallScopeError {
	NeedsArguments,
}

impl TypeCache {
	#[inline]
	pub fn get_or_intern(&self, type_: Type) -> TypeId {
		if let Some(id) = self.ids.get(&type_) {
			return *id;
		}
		self.intern(type_)
	}
	fn intern(&self, type_: Type) -> TypeId {
		let id = TypeId(self.types.push(type_.clone()).try_into().unwrap());
		self.ids.insert(type_, id);
		id
	}
	#[inline]
	pub fn resolve<T: Borrow<TypeId>>(&self, id: T) -> &Type {
		unsafe { self.types.get_unchecked(id.borrow().0 as usize) }
	}
	/// Creates a union type from multiple types.
	/// - Flattens nested unions
	/// - Deduplicates identical types
	/// - Returns the single type if only one remains after deduplication
	/// - Returns None if no types provided
	pub fn union(&self, types: impl IntoIterator<Item = TypeId>) -> Option<TypeId> {
		let mut flat: Vec<TypeId> = Vec::new();

		for tid in types {
			match self.resolve(tid) {
				Type::Union(inner) => flat.extend(inner),
				_ => flat.push(tid),
			}
		}

		// Deduplicate: sort by inner u32 for consistent ordering, then dedup
		flat.sort_by_key(|t| t.0);
		flat.dedup();

		match flat.len() {
			0 => None,
			1 => Some(flat[0]),
			_ => Some(self.get_or_intern(Type::Union(flat))),
		}
	}
}

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct TypeId(u32);

impl TypeId {
	#[inline]
	pub fn is_dictlike(&self) -> bool {
		type_cache().resolve(self).is_dictlike()
	}
	#[inline]
	pub fn is_dict(&self) -> bool {
		matches!(type_cache().resolve(self), Type::Dict(..))
	}
	#[inline]
	pub fn is_dictbag(&self) -> bool {
		matches!(type_cache().resolve(self), Type::DictBag(..))
	}
}

impl Debug for TypeId {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		_TR!(*self).fmt(f)
	}
}

#[derive(Default, Clone, PartialEq, Eq, Hash)]
pub struct Properties(Vec<(DictKey, TypeId)>);

impl Debug for Properties {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		self.0.fmt(f)
	}
}

impl Properties {
	pub fn set(&mut self, key: DictKey, val: TypeId) {
		if let Some(pos) = self.0.iter().position(|(prop, _)| *prop == key) {
			self.0[pos].1 = val;
		} else {
			self.0.push((key, val));
		}
	}
	#[inline]
	pub fn set_key(&mut self, key: ImStr, val: TypeId) {
		self.set(DictKey::String(key), val)
	}
	pub fn merge(&mut self, other: &Self) {
		for (key, val) in &other.0 {
			self.set(key.clone(), *val);
		}
	}
	#[inline]
	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}
	#[inline]
	pub fn splay(&self) -> &[(DictKey, TypeId)] {
		&self.0
	}
	#[inline]
	pub fn splay_mut(&mut self) -> &mut [(DictKey, TypeId)] {
		&mut self.0
	}
}

pub fn normalize<'r, 'n>(node: &'r mut Node<'n>) -> &'r mut Node<'n> {
	let mut cursor = node.walk();
	while matches!(
		node.kind(),
		"expression_statement" | "parenthesized_expression" | "module"
	) {
		let Some(child) = node.named_children(&mut cursor).find(|child| child.kind() != "comment") else {
			break;
		};
		*node = child;
	}
	node
}

#[rustfmt::skip]
query! {
	MappedCall(Callee, Iter);
((call
  (attribute (_) @CALLEE (identifier) @_mapped)
  (argument_list [
    (lambda (lambda_parameters . (identifier) @ITER))
    (keyword_argument
      (identifier) @_func
      (lambda (lambda_parameters . (identifier) @ITER)))]))
  (#match? @_func "^(func|key)$")
  (#match? @_mapped "^(mapp|filter|sort|group)ed$"))
}

#[rustfmt::skip]
query! {
	PythonBuiltinCall(Append, AppendList, AppendMap, AppendMapKey, AppendValue, UpdateMap, UpdateArgs);
// value.append(...) OR value['foobar'].append(...)
(call
  (attribute
    (subscript (identifier) @APPEND_MAP (string (string_content) @APPEND_MAP_KEY))
    (identifier) @_append)
  (argument_list . (_) @APPEND_VALUE)
  (#eq? @_append "append"))

(call
  (attribute
    (identifier) @APPEND_LIST
    (identifier) @APPEND)
  (argument_list . (_) @APPEND_VALUE)
  (#eq? @_append "append"))

// value.update(...)
(call
  (attribute
  	(identifier) @UPDATE_MAP
  	(identifier) @_update)
  (argument_list) @UPDATE_ARGS
  (#eq? @_update "update"))
}

#[rustfmt::skip]
query! {
	PyImportsQuery(ImportModule, ImportName, ImportAlias);

(import_from_statement
  module_name: (dotted_name) @IMPORT_MODULE
  name: (dotted_name) @IMPORT_NAME)

(import_from_statement
  module_name: (dotted_name) @IMPORT_MODULE
  name: (aliased_import
    name: (dotted_name) @IMPORT_NAME
    alias: (identifier) @IMPORT_ALIAS))

(import_statement
  name: (dotted_name) @IMPORT_NAME)

(import_statement
  name: (aliased_import
    name: (dotted_name) @IMPORT_NAME
    alias: (identifier) @IMPORT_ALIAS))
}

/// Parse import statements from Python content and return a map of imported names to their module paths.
pub fn parse_imports(root: Node, contents: &str) -> ImportMap {
	let query = PyImportsQuery::query();
	let mut cursor = QueryCursor::new();
	let mut imports = ImportMap::new();

	let mut matches = cursor.matches(query, root, contents.as_bytes());
	while let Some(match_) = matches.next() {
		let mut module_path = None;
		let mut import_name = None;
		let mut alias = None;

		for capture in match_.captures {
			let capture_text = &contents[capture.node.byte_range()];

			match PyImportsQuery::from(capture.index) {
				Some(PyImportsQuery::ImportModule) => {
					module_path = Some(capture_text.to_string());
				}
				Some(PyImportsQuery::ImportName) => {
					import_name = Some(capture_text.to_string());
				}
				Some(PyImportsQuery::ImportAlias) => {
					alias = Some(capture_text.to_string());
				}
				_ => {}
			}
		}

		if let Some(name) = import_name {
			let full_module_path = if let Some(module) = module_path {
				module // For "from module import name", the module path is just the module
			} else {
				name.clone() // For "import name", the module path is the name itself
			};

			let key = alias.unwrap_or_else(|| name.clone());
			imports.insert(
				key,
				ImportInfo {
					module_path: full_module_path,
					imported_name: name,
				},
			);
		}
	}

	imports
}

pub type ScopeControlFlow = ControlFlow<Option<Scope>, bool>;
impl Index {
	#[inline]
	pub fn model_of_range(
		&self,
		node: Node<'_>,
		range: ByteRange,
		contents: &str,
		current_path: Option<PathSymbol>,
	) -> Option<ModelName> {
		let (type_at_cursor, scope) = self.type_of_range(node, range, contents, current_path)?;
		self.try_resolve_model(_TR!(type_at_cursor), &scope)
	}
	/// As [`model_of_range`](Self::model_of_range), if it can be no other model.
	pub fn sure_model_of_range(
		&self,
		node: Node<'_>,
		range: ByteRange,
		contents: &str,
		current_path: Option<PathSymbol>,
	) -> Option<ModelName> {
		let (type_at_cursor, scope) = self.type_of_range(node, range, contents, current_path)?;
		self.sure_model(_TR!(type_at_cursor), &scope)
	}
	/// `current_path` is the file `contents` is from: what it imports, and the base classes of a
	/// test case, are looked up from there.
	pub fn type_of_range(
		&self,
		root: Node<'_>,
		range: ByteRange,
		contents: &str,
		current_path: Option<PathSymbol>,
	) -> Option<(TypeId, Scope)> {
		// Phase 1: Determine the scope.
		let (class, fn_scope, self_param) = match method_at(root, contents, range.start.0) {
			Some((class, method, self_param)) => (Some(class), method, self_param),
			None => (None, plain_function_at(root, range.start.0)?, ""),
		};
		let self_type = class.and_then(|class| model_name_of_class(class, contents));

		// Phase 1.5: Parse imports from the file
		let imports = self.imports_of(root, contents);

		// Phase 2: Build the scope up to offset
		// What contributes to a method scope's variables?
		// 1. Top-level statements; completely opaque to us.
		// 2. Class definitions; technically useless to us.
		//    Self-type analysis only uses a small part of the class definition.
		// 3. Parameters, e.g. self which always has a fixed type
		// 4. Assignments (including walrus-assignment)
		let mut scope = Scope::default();
		let self_type = self_type.map(|type_| &contents[type_.byte_range().shrink(1)]);
		scope.current_path = current_path;
		scope.imports = Some(imports);
		if let (Some(class), None) = (class, self_type) {
			scope.own_method = Some(Arc::new(scope::OwnMethod {
				self_param: self_param.into(),
				method: fn_scope.byte_range(),
				class: class.byte_range(),
			}));
		}
		if let Some(self_type) = self_type {
			scope.insert(self_param.to_string(), Type::Model(self_type.into()));
			scope.super_ = Some(self_param.into());
		}

		// special case: is this a property?
		// TODO: fields
		let node_at_cursor = fn_scope.descendant_for_byte_range(range.start.0, range.end.0)?;
		if node_at_cursor.kind() == "identifier" && fn_scope.child_by_field_name("name") == Some(node_at_cursor) {
			return Some((
				_T!(Type::Method(
					_I(self_type?).into(),
					contents[node_at_cursor.byte_range()].into()
				)),
				scope,
			));
		}

		// Phase 3: With the proper context available, determine the type of the node.
		self.type_of_node(Some(scope), fn_scope, range, contents)
	}
	pub fn type_of_node(
		&self,
		scope: Option<Scope>,
		node: Node<'_>,
		range: ByteRange,
		contents: &str,
	) -> Option<(TypeId, Scope)> {
		let scope = scope.unwrap_or_default();
		let (orig_scope, scope) = Self::walk_scope(node, Some(scope), |scope, node| {
			self.build_scope(scope, node, range.end.0, contents)
		});
		let scope = scope.unwrap_or(orig_scope);
		let node_at_cursor = node.descendant_for_byte_range(range.start.0, range.end.0)?;
		let type_at_cursor = self.type_of(node_at_cursor, &scope, contents)?;
		Some((type_at_cursor, scope))
	}
	/// Builds the scope up to `offset`, in bytes.
	///
	/// #### About [ScopeControlFlow]
	/// This is one of the rare occasions where [ControlFlow] is used. It is similar to
	/// [Result] in that the try-operator (?) can be used to end iteration on a
	/// [ControlFlow::Break]. Otherwise, [ControlFlow::Continue] has a continuation value
	/// that must be passed up the chain, since it indicates whether [Scope::enter] was called.
	pub fn build_scope(&self, scope: &mut Scope, node: Node, offset: usize, contents: &str) -> ScopeControlFlow {
		if node.start_byte() > offset {
			return ControlFlow::Break(Some(core::mem::take(scope)));
		}
		match node.kind() {
			"block" => {
				if let Some(leaves) = branch_before(node, offset) {
					if leaves {
						scope.enter(true);
					} else {
						scope.enter_branch();
					}
					return ControlFlow::Continue(true);
				}
			}
			"if_statement" | "match_statement" if !node.byte_range().contains_end(offset) => {
				// what a `match` has no case for is not looked into
				let otherwise = (node.named_children(&mut node.walk())).any(|clause| clause.kind() == "else_clause");
				scope.enter_choice(otherwise);
				return ControlFlow::Continue(true);
			}
			"case_clause" => {
				for pattern in PreTravel::new(node) {
					match pattern.kind() {
						"block" => break,
						"identifier" if is_capture(pattern) => self.bind(pattern, None, scope, contents),
						_ => {}
					}
				}
			}
			"while_statement" if node.byte_range().contains_end(offset) => {
				self.bind_round_before(node, None, scope, contents);
			}
			"assignment" | "named_expression" => {
				let side =
					|field: &str, or: &str| (node.child_by_field_name(field)).or_else(|| node.child_by_field_name(or));
				// `rec: Model` has no value, and in `rec = rec.partner_id` the second one is still the old
				let (Some(lhs), Some(rhs)) = (side("left", "name"), side("right", "value")) else {
					return ControlFlow::Continue(false);
				};
				if rhs.byte_range().contains_end(offset) {
					return ControlFlow::Continue(false);
				}
				if lhs.kind() == "subscript"
					&& let Some(map) = dig!(lhs, identifier)
					&& let Some(key) = dig!(lhs, string[1].string_content[1])
					&& let type_ = self.type_of(rhs, scope, contents)
					&& let Some(Type::DictBag(properties)) = scope.get_mut(&contents[map.byte_range()])
				{
					let type_ = type_.unwrap_or_else(|| _T!(Type::Value));
					let key = &contents[key.byte_range()];
					properties.set_key(key.into(), type_);
				} else if !matches!(lhs.kind(), "attribute" | "subscript") {
					self.bind(lhs, self.type_of(rhs, scope, contents), scope, contents);
				}
			}
			"for_statement" => {
				// (for_statement left right body)
				scope.enter_branch();
				if let (Some(lhs), Some(rhs)) = (node.child_by_field_name("left"), node.child_by_field_name("right"))
					&& !rhs.byte_range().contains_end(offset)
				{
					let each = (self.type_of(rhs, scope, contents)).and_then(|type_| self.type_of_iterable(type_));
					if node.byte_range().contains_end(offset) {
						self.bind_round_before(node, Some((lhs, each)), scope, contents);
					}
					self.bind(lhs, each, scope, contents);
				}
				return ControlFlow::Continue(true);
			}
			"function_definition" => {
				let function = node;
				let mut inherit_super = false;
				let mut node = node;
				while let Some(parent) = node.parent() {
					match parent.kind() {
						"decorated_definition" => {
							node = parent;
							continue;
						}
						"block" => inherit_super = parent.parent().is_some_and(|gp| gp.kind() == "class_definition"),
						_ => {}
					}
					break;
				}
				scope.enter(inherit_super);
				self.bind_parameters(function, is_nested_function(function), scope, contents);
				return ControlFlow::Continue(true);
			}
			"list_comprehension" | "set_comprehension" | "dictionary_comprehension" | "generator_expression"
				if node.byte_range().contains(&offset) =>
			{
				self.bind_comprehension(node, Some(offset), scope, contents);
			}
			"lambda" if node.byte_range().contains_end(offset) => {
				let records = self.mapped_over(node, scope, contents);
				self.bind_parameters(node, true, scope, contents);
				// model.{mapped,filtered,sorted,*}(lambda rec: ..)
				if let Some(records) = records
					&& let Some(rec) = dig!(node, lambda_parameters.identifier)
				{
					self.bind(rec, Some(records), scope, contents);
				}
			}
			// what it adds to a list is not there yet
			"call" if node.byte_range().contains_end(offset) => {}
			"call" => {
				let query = PythonBuiltinCall::query();
				let mut cursor = QueryCursor::new();
				let mut matches = cursor.matches(query, node, contents.as_bytes());
				let Some(call) = matches.next() else {
					return ControlFlow::Continue(false);
				};
				if let Some(value) = call.nodes_for_capture_index(PythonBuiltinCall::AppendValue as _).next()
					&& let Some(tid) = self.type_of(value, scope, contents)
				{
					if let Some(list) = call.nodes_for_capture_index(PythonBuiltinCall::AppendList as _).next() {
						if let Some(Type::List(slot @ ListElement::Vacant)) =
							scope.get_mut(&contents[list.byte_range()])
						{
							*slot = ListElement::Occupied(tid);
						}
					} else if let Some(map) = call.nodes_for_capture_index(PythonBuiltinCall::AppendMap as _).next() {
						let Some(key) = call
							.nodes_for_capture_index(PythonBuiltinCall::AppendMapKey as _)
							.next()
						else {
							return ControlFlow::Continue(false);
						};
						let key = &contents[key.byte_range()];

						if let Some(Type::DictBag(properties)) = scope.get_mut(&contents[map.byte_range()])
							&& let Some((_, slot)) = properties.splay_mut().iter_mut().find(|(prop, id)| match prop {
								DictKey::String(prop) => {
									prop.as_str() == key && _T!(Type::List(ListElement::Vacant)) == *id
								}
								DictKey::Type(_) => false,
							}) {
							*slot = _T!(Type::List(ListElement::Occupied(tid)));
						}
					}
				} else if let Some(map) = call.nodes_for_capture_index(PythonBuiltinCall::UpdateMap as _).next() {
					let Some(Type::DictBag(properties)) = scope.get_mut(&contents[map.byte_range()]) else {
						return ControlFlow::Continue(false);
					};
					let Some(args) = call.nodes_for_capture_index(PythonBuiltinCall::UpdateArgs as _).next() else {
						return ControlFlow::Continue(false);
					};

					let mut properties = core::mem::take(properties);
					let mut cursor = args.walk();
					let mut children = args.named_children(&mut cursor).peekable();
					if let Some(first) = children.peek()
						&& let Some(tid) = self.type_of(*first, scope, contents)
						&& let Type::DictBag(update_props) = _TR!(tid)
					{
						properties.merge(update_props);
						children.next();
					}

					for arg in children {
						if let Some((arg, value)) = arg.as_keyword_argument() {
							let key = &contents[arg.byte_range()];
							let type_ = self.type_of(value, scope, contents).unwrap_or_else(|| _T!(Type::Value));
							properties.set_key(key.into(), type_);
						} else if arg.kind() == "dictionary_splat"
							&& let Some(value) = arg.python_nth_named_child::<0>()
							&& let Some(tid) = self.type_of(value, scope, contents)
							&& let Type::DictBag(update_props) = _TR!(tid)
						{
							properties.merge(update_props);
						}
					}

					scope.insert(contents[map.byte_range()].to_string(), Type::DictBag(properties));
				}
			}
			"with_statement" => {
				// with Form(self.env['..']) as alias:
				// (with_statement
				// 	 (with_clause
				//     (with_item
				//       (as_pattern
				//         (call (identifier) ..)
				//         (as_pattern_target (identifier))))))
				if let Some(clause) = dig!(node, with_clause) {
					for item in clause.named_children(&mut clause.walk()) {
						if let Some(as_pattern) = dig!(item, as_pattern)
							&& let Some(value) = as_pattern.python_nth_named_child::<0>()
							&& let Some(target) = dig!(as_pattern, as_pattern_target[1])
							&& let Some(alias) = target.python_nth_named_child::<0>()
						{
							self.bind(alias, self.type_of(value, scope, contents), scope, contents);
						}
					}
				}
			}
			"except_clause" => {
				// except ExceptionType as alias:
				// Structure with alias:
				//   (except_clause
				//     (as_pattern
				//       (identifier)           ; exception type
				//       (as_pattern_target
				//         (identifier)))       ; alias
				//     (block ...))
				// Structure without alias:
				//   (except_clause
				//     (identifier)             ; exception type
				//     (block ...))
				// Structure with tuple:
				//   (except_clause
				//     (as_pattern
				//       (tuple ...)            ; exception types
				//       (as_pattern_target
				//         (identifier)))       ; alias
				//     (block ...))
				if let Some(as_pattern) = dig!(node, as_pattern)
					&& let Some(as_pattern_target) = dig!(as_pattern, as_pattern_target[1])
					&& let Some(alias) = dig!(as_pattern_target, identifier)
				{
					let alias_name = &contents[alias.byte_range()];
					// Get the exception type(s)
					if let Some(exc_type) = as_pattern.python_nth_named_child::<0>() {
						let type_ = match exc_type.kind() {
							"identifier" => {
								// Single exception type: `except ValueError as e:`
								let exc_name = &contents[exc_type.byte_range()];
								Type::PyBuiltin(exc_name.into())
							}
							"tuple" => {
								// Multiple exception types: `except (ValueError, KeyError) as e:`
								// Create a union of all exception types
								let mut cursor = exc_type.walk();
								let type_ids: Vec<TypeId> = exc_type
									.named_children(&mut cursor)
									.filter(|child| child.kind() == "identifier")
									.map(|child| {
										let exc_name = &contents[child.byte_range()];
										_T!(Type::PyBuiltin(exc_name.into()))
									})
									.collect();
								match type_cache().union(type_ids) {
									Some(tid) => type_cache().resolve(tid).clone(),
									None => Type::PyBuiltin("Exception".into()),
								}
							}
							_ => Type::PyBuiltin("Exception".into()),
						};
						scope.insert(alias_name.to_string(), type_);
					}
				}
			}
			_ => {}
		}

		ControlFlow::Continue(false)
	}
	/// [Type::Value] is not returned by this method.
	pub fn type_of(&self, mut node: Node, scope: &Scope, contents: &str) -> Option<TypeId> {
		// What contributes to value types?
		// 1. *.env['foo'] => Model('foo')
		// 2. *.env.ref(<record-id>) => Model(<model of record-id>)

		// What preserves value types?
		// 1. for foo in bar;
		//    bar: 't => foo: 't
		// 2. foo = bar;
		//    bar: 't => foo: 't (and various other operators)
		// 3. foo.sudo();
		//    foo: 't => foo.sudo(): 't
		//    sudo, with_user, with_env, with_context, ..
		// 4. [foo for foo in bar];
		//    bar: 't => foo: 't
		// 5: foo[..]
		//    foo: 't => foo[..]: 't

		// What transforms value types?
		// 1. foo.bar;
		//    foo: Model('t) => bar: Model('t).field('bar')
		// 2. foo.mapped('..')
		//    foo: Model('t) => _: Model('t).mapped('..')
		// 3. foo.mapped(lambda rec: 't): 't
		#[cfg(debug_assertions)]
		if node.byte_range().len() <= 64 {
			tracing::trace!("type_of {} '{}'", node.kind(), &contents[node.byte_range()]);
		} else {
			tracing::trace!("type_of {} range={:?}", node.kind(), node.byte_range());
		}
		match normalize(&mut node).kind() {
			"subscript" => {
				let lhs = node.child_by_field_name("value")?;
				let rhs = node.child_by_field_name("subscript")?;
				let obj_ty = self.type_of(lhs, scope, contents)?;
				match _TR!(obj_ty) {
					Type::Env if rhs.kind() == "string" => {
						Some(_T!(Type::Model(contents[rhs.byte_range().shrink(1)].into())))
					}
					Type::Env => Some(_T!["unknown"]),
					Type::Model(_) => Some(obj_ty),
					Type::Dict(key, value) => {
						let rhs = self.type_of(rhs, scope, contents);
						// FIXME: We trust that the user makes the correct judgment here and returns the type requested.
						rhs.is_none_or(|rhs| rhs == *key).then_some(*value)
					}
					Type::DictBag(properties) => {
						// compare by key
						if let Some(rhs) = dig!(rhs, string_content[1]) {
							let rhs = &contents[rhs.byte_range()];
							for (key, value) in properties.splay() {
								match key {
									DictKey::String(key) if key.as_str() == rhs => {
										return Some(*value);
									}
									DictKey::String(_) | DictKey::Type(_) => {}
								}
							}
							return None;
						}

						// compare by type
						let rhs = self.type_of(rhs, scope, contents)?;
						for (key, value) in properties.splay() {
							match key {
								DictKey::Type(key) if *key == rhs => return Some(*value),
								DictKey::Type(_) | DictKey::String(_) => {}
							}
						}

						None
					}
					// FIXME: Again, just trust that the user is doing the right thing.
					Type::List(ListElement::Occupied(slot)) => Some(*slot),
					_ => None,
				}
			}
			"attribute" => self.type_of_attribute_node(node, scope, contents),
			"identifier" => {
				if let Some(parent) = node.parent()
					&& parent.kind() == "attribute"
					&& parent.python_nth_named_child::<0>().unwrap() != node
				{
					return self.type_of_attribute_node(parent, scope, contents);
				}

				let key = &contents[node.byte_range()];
				if key == "super" {
					return Some(_T!(Type::Super));
				}
				if let Some(type_) = scope.get(key) {
					return (*type_ != Type::Value).then(|| _T!(type_.clone()));
				}
				if key == "request" {
					return Some(_T!(Type::HttpRequest));
				}
				// the argument of a hook, or the global of a script
				if key == "env" {
					return Some(_T!(Type::Env));
				}
				None
			}
			"assignment" => {
				let rhs = node.python_nth_named_child::<1>()?;
				self.type_of(rhs, scope, contents)
			}
			"call" => self.type_of_call_node(node, scope, contents),
			"binary_operator" => {
				if let Some(left) = node.child_by_field_name("left")
					&& let Some(left) = self.type_of(left, scope, contents)
				{
					return Some(left);
				}

				self.type_of(node.child_by_field_name("right")?, scope, contents)
			}
			"boolean_operator" => {
				// For `or`: result could be either left or right
				// For `and`: if truthy returns right, if falsy returns left
				// In both cases, the result is a union of both types. What is falsy is no record worth
				// mentioning, so that of an unknown type on the left of an `and` says nothing.
				let left = node
					.child_by_field_name("left")
					.and_then(|n| self.type_of(n, scope, contents));
				let right = node
					.child_by_field_name("right")
					.and_then(|n| self.type_of(n, scope, contents));

				let is_and = (node.child_by_field_name("operator")).is_some_and(|operator| operator.kind() == "and");
				if is_and && left.is_none() {
					return right;
				}
				either_type(left, right)
			}
			"conditional_expression" => {
				// a if b else c
				// In Python's AST: named_child(0) = consequence (a)
				//                  named_child(1) = condition (b)
				//                  named_child(2) = alternative (c)
				let then_ty = node
					.python_nth_named_child::<0>()
					.and_then(|child| self.type_of(child, scope, contents));
				let else_ty = node
					.python_nth_named_child::<2>()
					.and_then(|child| self.type_of(child, scope, contents));

				either_type(then_ty, else_ty)
			}
			"dictionary_comprehension" => {
				let pair = dig!(node, pair)?;
				let comprehension_scope = self.comprehension_scope(node, scope, contents);
				let pair_scope = comprehension_scope.as_ref().unwrap_or(scope);
				let lhs = pair
					.python_nth_named_child::<0>()
					.and_then(|lhs| self.type_of(lhs, pair_scope, contents));
				let rhs = pair
					.python_nth_named_child::<1>()
					.and_then(|lhs| self.type_of(lhs, pair_scope, contents));
				if lhs.is_some() || rhs.is_some() {
					let value_id = _T!(Type::Value);
					Some(_T!(Type::Dict(lhs.unwrap_or(value_id), rhs.unwrap_or(value_id))))
				} else {
					None
				}
			}
			"dictionary" => {
				let mut properties = Properties::default();
				for child in node.named_children(&mut node.walk()) {
					if child.kind() == "pair"
						&& let Some(lhs) = child.child_by_field_name("key")
						&& let Some(rhs) = child.child_by_field_name("value")
					{
						let key;
						if let Some(lhs) = dig!(lhs, string_content[1]) {
							key = DictKey::String(ImStr::from(&contents[lhs.byte_range()]));
						} else if matches!(lhs.kind(), "true" | "false" | "string" | "none" | "float" | "integer") {
							key = DictKey::Type(_T!( @contents[lhs.byte_range()]));
						} else if let Some(lhs) = self.type_of(lhs, scope, contents) {
							key = DictKey::Type(lhs);
						} else {
							continue;
						}

						let value = self.type_of(rhs, scope, contents).unwrap_or_else(|| _T!(Type::Value));
						properties.set(key, value);
					} else if child.kind() == "dictionary_splat"
						&& let Some(splat) = child.python_nth_named_child::<0>()
						&& let Some(splat) = self.type_of(splat, scope, contents)
						&& let Type::DictBag(splat) = _TR!(splat)
					{
						properties.merge(splat);
					}
				}
				Some(_T!(Type::DictBag(properties)))
			}
			"list" => {
				let mut slot = None;
				let mut all_known = true;
				for child in node.named_children(&mut node.walk()) {
					if child.kind() == "comment" {
						continue;
					}
					let type_ = self.type_of(child, scope, contents);
					all_known &= type_.is_some();
					slot = if slot.is_some() {
						either_type(slot, type_)
					} else {
						type_
					};
					// of a long list of values, the first will do
					if slot.is_some_and(|slot| !is_record_or_unknown(_TR!(slot))) {
						all_known = true;
						break;
					}
				}
				if !all_known && slot.is_some() {
					slot = either_type(slot, None);
				}
				Some(_T!(Type::List(slot.map_or(ListElement::Vacant, ListElement::Occupied))))
			}
			"expression_list" | "tuple" => {
				let mut cursor = node.walk();
				let value_id = _T!(Type::Value);
				let tuple = node.named_children(&mut cursor).filter_map(|child| {
					if child.kind() == "comment" {
						return None;
					}
					Some(self.type_of(child, scope, contents).unwrap_or(value_id))
				});
				Some(_T!(Type::Tuple(tuple.collect())))
			}
			"generator_expression" => {
				let body = node.python_nth_named_child::<0>()?;
				let comprehension_scope = self.comprehension_scope(node, scope, contents)?;
				let body_ty = self.type_of(body, &comprehension_scope, contents);
				Some(_T!(Type::Iterable(body_ty)))
			}
			"string" => Some(_T!( @ "str")),
			"integer" => Some(_T!( @ "int")),
			"float" => Some(_T!( @ "float")),
			"true" | "false" | "comparison_operator" => Some(_T!( @ "bool")),
			"none" => Some(_T!(Type::None)),
			_ => None,
		}
	}
	pub(crate) fn type_of_iterable(&self, tid: TypeId) -> Option<TypeId> {
		match _TR!(tid) {
			Type::Model(_) => Some(tid),
			Type::List(inner) => inner.clone().into(),
			Type::Iterable(inner) => *inner,
			Type::Tuple(elements) => {
				// Union of all tuple element types
				type_cache().union(elements.clone())
			}
			Type::Union(types) => {
				// Union of iterable element types from each union member
				let types = types
					.iter()
					.filter(|&&tid| !matches!(_TR!(tid), Type::None | Type::PyBuiltin(_)));
				self.known(types.map(|&tid| self.type_of_iterable(tid)))
			}
			_ => None,
		}
	}
	/// The union of `types`, if one of them is known at all.
	fn known(&self, types: impl Iterator<Item = Option<TypeId>>) -> Option<TypeId> {
		let types = types.map(|type_| type_.unwrap_or_else(|| _T!(Type::Value)));
		type_cache().union(types).filter(|&type_| *_TR!(type_) != Type::Value)
	}
	/// In a loop, a name may also be what the round before has bound it to further down.
	/// `target` is what a `for` binds itself, and to what.
	fn bind_round_before(
		&self,
		statement: Node,
		target: Option<(Node, Option<TypeId>)>,
		scope: &mut Scope,
		contents: &str,
	) {
		let Some(body) = statement.child_by_field_name("body") else {
			return;
		};
		let mut rebound = vec![];
		for node in PreTravel::new(body) {
			let target = match node.kind() {
				"assignment" | "for_statement" => node.child_by_field_name("left"),
				"named_expression" => node.child_by_field_name("name"),
				"as_pattern_target" => Some(node),
				_ => None,
			};
			for name in target.into_iter().flat_map(PreTravel::new) {
				let is_name = name.kind() == "identifier"
					&& !(name.parent()).is_some_and(|parent| matches!(parent.kind(), "attribute" | "subscript"));
				let name = &contents[name.byte_range()];
				if is_name && !rebound.contains(&name) && (scope.get(name)).is_some_and(|type_| !type_.is_dictlike()) {
					rebound.push(name);
				}
			}
		}
		if rebound.is_empty() {
			return;
		}
		let mut round = scope.clone();
		let depth = round.depth();
		if let Some((target, type_)) = target {
			self.bind(target, type_, &mut round, contents);
		}
		// what a `continue` leaves behind is there as well
		let after = statement.end_byte() + 1;
		let (mut round, _) = Self::walk_scope(body, Some(round), |scope, node| {
			self.build_scope(scope, node, after, contents).map_break(|_| None::<()>)
		});
		while round.depth() > depth {
			round.exit();
		}
		for name in rebound {
			if let Some(type_) = round.get(name) {
				scope.may_be(name.to_string(), type_.clone());
			}
		}
	}
	fn comprehension_scope(&self, node: Node, scope: &Scope, contents: &str) -> Option<Scope> {
		let mut comprehension_scope = Scope::new(Some(scope.clone()));
		self.bind_comprehension(node, None, &mut comprehension_scope, contents);
		Some(comprehension_scope)
	}
	/// Binds the names a comprehension is over: those of its clauses before the one that has
	/// `offset` in what it goes through.
	fn bind_comprehension(&self, node: Node, offset: Option<usize>, scope: &mut Scope, contents: &str) {
		// (_ body: _ (for_in_clause left: _ right: _) ..)
		for clause in node.named_children(&mut node.walk()) {
			if clause.kind() == "for_in_clause"
				&& let (Some(lhs), Some(rhs)) =
					(clause.child_by_field_name("left"), clause.child_by_field_name("right"))
			{
				if offset.is_some_and(|offset| rhs.byte_range().contains_end(offset)) {
					return;
				}
				let each = (self.type_of(rhs, scope, contents)).and_then(|type_| self.type_of_iterable(type_));
				self.bind(lhs, each, scope, contents);
			}
		}
	}
	/// The type of `records` in `records.filtered(lambda rec: ..)`, by the lambda.
	fn mapped_over(&self, lambda: Node, scope: &Scope, contents: &str) -> Option<TypeId> {
		let mut call = lambda.parent()?;
		while matches!(call.kind(), "argument_list" | "keyword_argument") {
			call = call.parent()?;
		}
		if call.kind() != "call" {
			return None;
		}
		let mut cursor = QueryCursor::new();
		let mut matches = cursor.matches(MappedCall::query(), call, contents.as_bytes());
		while let Some(mapped) = matches.next() {
			let capture = |capture: MappedCall| mapped.nodes_for_capture_index(capture as _).next();
			let of = capture(MappedCall::Iter).and_then(|iter| iter.parent()?.parent());
			if of == Some(lambda) {
				return self.type_of(capture(MappedCall::Callee)?, scope, contents);
			}
		}
		None
	}
	/// Binds the parameters of a function or lambda to their defaults. Those that are bound already
	/// hold what it is called with, or `self`, unless they are names `around` it that these hide.
	fn bind_parameters(&self, function: Node, around: bool, scope: &mut Scope, contents: &str) {
		let Some(parameters) = function.child_by_field_name("parameters") else {
			return;
		};
		// all of them first: `lambda rec=rec: ..` takes the one around it
		let defaults = (parameters.named_children(&mut parameters.walk()))
			.filter_map(|parameter| {
				let name = match parameter.kind() {
					"identifier" => parameter,
					_ => (parameter.child_by_field_name("name")).or_else(|| parameter.python_nth_named_child::<0>())?,
				};
				if !around && scope.get(&contents[name.byte_range()]).is_some() {
					return None;
				}
				let default = (parameter.child_by_field_name("value"))
					.and_then(|default| self.type_of(default, scope, contents))
					// `partner=None` says that it can be left out, not what it is
					.filter(|&default| !matches!(_TR!(default), Type::None | Type::PyBuiltin(_)));
				Some((name, default))
			})
			.collect::<Vec<_>>();
		for (name, default) in defaults {
			self.bind(name, default, scope, contents);
		}
	}
	fn wrap_in_container<F: FnOnce(Type) -> Type>(type_: Type, producer: F) -> Type {
		match type_ {
			Type::Model(..) => type_,
			_ => producer(type_),
		}
	}
	fn type_of_call_node(&self, call: Node<'_>, scope: &Scope, contents: &str) -> Option<TypeId> {
		let func = call.python_nth_named_child::<0>()?;
		if func.kind() == "identifier" {
			match &contents[func.byte_range()] {
				"zip" => {
					let args = call.python_nth_named_child::<1>()?;
					let mut cursor = args.walk();
					let value_id = _T!(Type::Value);
					let children = args.named_children(&mut cursor).map(|child| {
						let tid = self.type_of(child, scope, contents).unwrap_or(value_id);
						self.type_of_iterable(tid).unwrap_or(value_id)
					});
					let tuple = _T!(Type::Tuple(children.collect()));
					return Some(_T!(Type::Iterable(Some(tuple))));
				}
				"enumerate" => {
					let arg = call.python_nth_named_child::<1>()?.python_nth_named_child::<0>();
					let arg = arg
						.and_then(|arg| self.type_of(arg, scope, contents))
						.unwrap_or_else(|| _T!(Type::Value));
					let intid = _T!(Type::PyBuiltin("int".into()));
					let tuple = _T!(Type::Tuple(vec![intid, arg]));
					return Some(_T!(Type::Iterable(Some(tuple))));
				}
				"tuple" => {
					let args = call.python_nth_named_child::<1>()?;
					if args.kind() == "argument_list" {
						let mut cursor = args.walk();
						let value_id = _T!(Type::Value);
						let children = args
							.named_children(&mut cursor)
							.map(|child| self.type_of(child, scope, contents).unwrap_or(value_id));
						return Some(_T!(Type::Tuple(children.collect())));
					}
				}
				"defaultdict" => {
					let arg = call.python_nth_named_child::<1>()?.python_nth_named_child::<0>()?;
					if matches!(&contents[arg.byte_range()], "list" | "dict" | "float" | "int") {
						// TODO: consider more general functions and type ctors
						return Some(_T!(Type::Dict(
							_T!(Type::Value),
							_T!(Type::PyBuiltin(contents[arg.byte_range()].into()))
						)));
					}
					if arg.kind() != "lambda" {
						return Some(_T!(Type::Dict(_T!(Type::Value), _T!(Type::Value))));
					}
					// (lambda body: (_))
					let body = arg.child_by_field_name("body")?;
					let body_ty = self.type_of(body, scope, contents).unwrap_or_else(|| _T!(Type::Value));
					return Some(_T!(Type::Dict(_T!(Type::Value), body_ty)));
				}
				"next" => {
					let arg = dig!(call, generator_expression[1]).or_else(|| dig!(call, [1].[0]))?;
					let arg = self.type_of(arg, scope, contents)?;
					let iter = self.type_of_iterable(arg)?;
					return Some(iter);
				}
				// form = Form(self.env[".."])
				"Form" => return self.type_of(dig!(call, [1].[0])?, scope, contents),
				"super" => {}
				// a parameter, or what a local variable holds
				func_name if scope.get(func_name).is_some() => return None,
				func_name => {
					// Try to look up as a module-level function
					use crate::model::Function;
					let func_sym: Symbol<Function> = _I(func_name).into();

					// First, try to find in the current file
					if let Some(current_path) = scope.current_path
						&& let Some(funcs) = self.functions.get(&current_path)
						&& funcs.contains_key(&func_sym)
					{
						// Found function in current file - evaluate its return type
						if let Some(rtype) = self.eval_function_rtype(func_sym, current_path) {
							return Some(rtype);
						}
					}

					// Check if this is an imported function
					if let Some(import_info) = scope.get_import(func_name) {
						// Resolve the import to a file path
						if let Some(file_path) = self.resolve_py_module(&import_info.module_path) {
							let import_func_sym: Symbol<Function> = _I(&import_info.imported_name).into();
							if let Some((path_sym, _)) = self.functions.find_in_file(&file_path, &import_func_sym)
								&& let Some(rtype) = self.eval_function_rtype(import_func_sym, path_sym)
							{
								return Some(rtype);
							}
						}
					}

					// Fall back to global search
					if let Some((path, _)) = self.functions.find_by_name(&func_sym)
						&& let Some(rtype) = self.eval_function_rtype(func_sym, path)
					{
						return Some(rtype);
					}

					return None;
				}
			};
		}

		let Some(func) = self.type_of(func, scope, contents) else {
			let object = func.child_by_field_name("object")?;
			let method = &contents[func.child_by_field_name("attribute")?.byte_range()];
			if let Some(known) = self.known_on_self(object, &format!("{method}()"), scope, contents) {
				return Some(known);
			}
			let class = class::plain_class_of_self(object, contents)?;
			return self.plain_class_method_rtype(class, contents, scope.current_path, method);
		};
		self.type_of_call(func, call, scope, contents)
	}
	/// What `call` returns when what it calls is of type `func`.
	fn type_of_call(&self, func: TypeId, call: Node<'_>, scope: &Scope, contents: &str) -> Option<TypeId> {
		match _TR!(func) {
			Type::Union(types) => {
				self.known((types.iter()).map(|&func| self.type_of_call(func, call, scope, contents)))
			}
			// self.env(user=..)
			Type::Env => Some(func),
			Type::RefFn => {
				let xml_id = dig!(call, [1].[0].string_content[1])?;
				let record = self.records.get(&_G(&contents[xml_id.byte_range()])?)?;
				let model = match record.model {
					Some(model) => _R(model).into(),
					None => "_unknown".into(),
				};
				Some(_T!(Type::Model(model)))
			}
			Type::ModelFn(model) => Some(_T!(Type::Model(model.clone()))),
			Type::Model(model) => Some(_T!(Type::Model(model.clone()))),
			Type::Super => Some(_T!(scope.get(scope.super_.as_deref()?).cloned()?)),
			Type::Method(model, mapped) if mapped.as_str() == "mapped" => {
				// (call (_) @func (argument_list . [(string) (lambda)] @mapped))
				let mapped = call.python_nth_named_child::<1>()?.python_nth_named_child::<0>()?;
				match mapped.kind() {
					"string" => {
						let mut model: Spur = (*model).into();
						let mut mapped = &contents[mapped.byte_range().shrink(1)];
						self.models.resolve_mapped(&mut model, &mut mapped, None).ok()?;
						let type_ = self.type_of_attribute(&Type::Model(_R(model).into()), mapped, scope)?;
						let type_ = Index::wrap_in_container(type_, |it| Type::List(ListElement::Occupied(_T!(it))));
						Some(_T!(type_))
					}
					"lambda" => {
						// (lambda (lambda_parameters)? body: (_))
						let mut scope = Scope::new(Some(scope.clone()));
						if let Some(params) = mapped.child_by_field_name(b"parameters") {
							let first_arg = params.python_nth_named_child::<0>()?;
							if first_arg.kind() == "identifier" {
								let first_arg = &contents[first_arg.byte_range()];
								scope.insert(first_arg.to_string(), Type::Model(_R(model).into()));
							}
						}
						let body = mapped.child_by_field_name(b"body")?;
						let type_ = self.type_of(body, &scope, contents).unwrap_or_else(|| _T!(Type::Value));
						let type_ = Index::wrap_in_container(_TR!(type_).clone(), |it| {
							Type::List(ListElement::Occupied(_T!(it)))
						});
						Some(_T!(type_))
					}
					_ => None,
				}
			}
			Type::Method(model, grouped) if grouped.as_str() == "grouped" => {
				// (call (_) @func (argument_list . [(string) (lambda)] @mapped))
				let grouped = call.python_nth_named_child::<1>()?.python_nth_named_child::<0>()?;
				match grouped.kind() {
					"string" => {
						let mut model: Spur = (*model).into();
						let mut grouped = &contents[grouped.byte_range().shrink(1)];
						self.models.resolve_mapped(&mut model, &mut grouped, None).ok()?;
						let model = Type::Model(_R(model).into());
						let groupby = self.type_of_attribute(&model, grouped, scope)?;
						Some(_T!(Type::Dict(_T!(groupby), _T!(model))))
					}
					"lambda" => {
						let mut scope = Scope::new(Some(scope.clone()));
						if let Some(params) = grouped.child_by_field_name(b"parameters") {
							let first_arg = params.python_nth_named_child::<0>()?;
							if first_arg.kind() == "identifier" {
								let first_arg = &contents[first_arg.byte_range()];
								scope.insert(first_arg.to_string(), Type::Model(_R(model).into()));
							}
						}
						let body = grouped.child_by_field_name(b"body")?;
						let groupby = self.type_of(body, &scope, contents).unwrap_or_else(|| _T!(Type::Value));
						let model = Type::Model(_R(model).into());
						Some(_T!(Type::Dict(groupby, _T!(model))))
					}
					_ => None,
				}
			}
			Type::Method(model, read_group) if read_group.as_str() == "_read_group" => {
				let mut groupby = vec![];
				let mut aggs = vec![];
				let args = call.python_nth_named_child::<1>()?;

				fn gather_attributes<'out>(contents: &'out str, arg: Node, out: &mut Vec<&'out str>) {
					let mut cursor = arg.walk();
					for field in arg.named_children(&mut cursor) {
						if let Some(field) = dig!(field, string_content[1]) {
							let mut field = &contents[field.byte_range()];
							if let Some((inner, _)) = field.split_once(':') {
								field = inner;
							}
							out.push(field);
						}
					}
				}

				for (idx, arg) in args.named_children(&mut args.walk()).enumerate().take(3) {
					if let Some((arg, value)) = arg.as_keyword_argument() {
						let out = match &contents[arg.byte_range()] {
							"groupby" => &mut groupby,
							"aggregates" => &mut aggs,
							_ => continue,
						};
						if value.kind() != "list" {
							continue;
						}
						gather_attributes(contents, value, out);
						continue;
					}

					if arg.kind() != "list" || idx > 2 || idx == 0 {
						continue;
					}

					let out = if idx == 1 { &mut groupby } else { &mut aggs };
					gather_attributes(contents, arg, out);
				}

				groupby.extend(aggs);
				groupby.dedup();
				let model = Type::Model(_R(*model).into());
				let value_id = _T!(Type::Value);
				// FIXME: This is not quite correct as only recordset and numeric aggregations make sense.
				let aggs = groupby
					.into_iter()
					.map(|attr| match self.type_of_attribute(&model, attr, scope) {
						Some(type_) => _T!(type_),
						None => value_id,
					});
				let tuple = _T!(Type::Tuple(aggs.collect()));
				Some(_T!(Type::List(ListElement::Occupied(tuple))))
			}
			Type::Method(model, read) if read.as_str() == "read" => {
				let model = Type::Model(_R(model).into());
				let fields = dig!(call, [1].list)?;
				let mut dict = Properties::default();
				for field in fields.named_children(&mut fields.walk()) {
					let Some(field) = dig!(field, string_content[1]) else {
						continue;
					};
					let key = &contents[field.byte_range()];
					if let Some(field_ty) = self.type_of_attribute(&model, key, scope) {
						dict.set_key(key.into(), _T!(field_ty));
					}
				}
				Some(_T!(Type::List(ListElement::Occupied(_T!(Type::DictBag(dict))))))
			}
			Type::Method(model, method) => {
				let method = _G(method)?;
				let args = self.prepare_call_scope(*model, method.into(), call, scope, contents);
				match args {
					Ok(args) => Some(self.eval_method_rtype(method.into(), **model, args)?),
					Err(PrepareCallScopeError::NeedsArguments) => {
						self.eval_method_rtype(method.into(), **model, None);
						let args = self
							.prepare_call_scope(*model, method.into(), call, scope, contents)
							.inspect_err(|_| {
								error!(
									"bug: eval_method_rtype could not prepare args after first eval for {}::{}",
									_R(**model),
									_R(method)
								)
							})
							.unwrap_or_default();
						Some(self.eval_method_rtype(method.into(), **model, args)?)
					}
				}
			}
			Type::PythonMethod(dict, method) if dict.is_dict() => {
				let Type::Dict(lhs, rhs) = _TR!(dict) else {
					unreachable!()
				};
				match method.as_str() {
					"items" => {
						let tuple = _T!(Type::Tuple(vec![*lhs, *rhs]));
						Some(_T!(Type::Iterable(Some(tuple))))
					}
					"get" => Some(*rhs),
					_ => None,
				}
			}
			Type::PythonMethod(dictbag, method) if dictbag.is_dictbag() => {
				let Type::DictBag(items) = _TR!(dictbag) else {
					unreachable!()
				};
				match method.as_str() {
					"get" => {
						let args = call.python_nth_named_child::<1>()?;
						let arg_as_string = dig!(args, string.string_content[1]);
						let argtype = args
							.python_nth_named_child::<0>()
							.and_then(|node| self.type_of(node, scope, contents))
							.unwrap_or_else(|| _T!(Type::Value));
						items.splay().iter().find_map(|(key, val)| match key {
							DictKey::String(key) => match arg_as_string {
								None => None,
								Some(arg) => (key.as_str() == &contents[arg.byte_range()]).then_some(*val),
							},
							DictKey::Type(key) => (*key == argtype).then_some(*val),
						})
					}
					_ => None,
				}
			}
			Type::HttpRequest
			| Type::Value
			| Type::PyBuiltin(..)
			| Type::Dict(..)
			| Type::DictBag(..)
			| Type::List(..)
			| Type::Iterable(..)
			| Type::Tuple(..)
			| Type::PythonMethod(..)
			| Type::Function(..)
			| Type::None => None,
		}
	}

	#[instrument(level = "trace", skip_all, fields(model, method), ret)]
	fn prepare_call_scope(
		&self,
		model: ModelName,
		method: Symbol<Method>,
		call: Node,
		scope: &Scope,
		contents: &str,
	) -> Result<Option<(Vec<ImStr>, Scope)>, PrepareCallScopeError> {
		// (call
		//   (arguments_list
		//     (_)
		//     (keyword_argument (identifier) (_))))
		let arguments_list = some!(dig!(call, argument_list[1]));

		let model = some!(self.models.populate_properties(model, &[]));
		let method = some!(some!(model.methods.as_ref()).get(&method));
		let arguments = method.arguments.clone().ok_or(PrepareCallScopeError::NeedsArguments)?;
		if arguments.is_empty() {
			return Ok(None);
		}

		drop(model);
		let mut argtypes = Scope::new(None);
		let mut args = vec![];
		for (idx, arg) in arguments_list.named_children(&mut arguments_list.walk()).enumerate() {
			if let Some((arg, value)) = arg.as_keyword_argument() {
				let key = &contents[arg.byte_range()];
				if !arguments.iter().any(|arg| match arg {
					FunctionParam::Named(arg) => arg.as_str() == key,
					_ => false,
				}) {
					continue;
				}
				let Some(tid) = self.type_of(value, scope, contents) else {
					continue;
				};
				args.push(key.into());
				argtypes.insert(key.to_string(), _TR!(tid).clone());
			} else if let Some(FunctionParam::Param(argname)) = arguments.get(idx)
				&& let Some(tid) = self.type_of(arg, scope, contents)
			{
				args.push(argname.clone());
				argtypes.insert(argname.to_string(), _TR!(tid).clone());
			} else {
				continue;
			}
		}

		Ok(Some((args, argtypes)))
	}
	#[instrument(level = "debug", skip_all, ret)]
	fn type_of_attribute_node(&self, attribute: Node<'_>, scope: &Scope, contents: &str) -> Option<TypeId> {
		let lhs = attribute.python_nth_named_child::<0>()?;
		let rhs = attribute.python_nth_named_child::<1>()?;
		let attrname = &contents[rhs.byte_range()];
		let Some(lhsid) = self.type_of(lhs, scope, contents) else {
			if let Some(known) = self.known_on_self(lhs, attrname, scope, contents) {
				return Some(known);
			}
			let class = class::plain_class_of_self(lhs, contents)?;
			return self.plain_class_attribute(class, contents, scope.current_path, attrname);
		};
		self.type_of_attribute_on(lhsid, rhs, scope, contents)
	}
	/// The type of the attribute `rhs` of something of type `lhsid`.
	fn type_of_attribute_on(&self, lhsid: TypeId, rhs: Node<'_>, scope: &Scope, contents: &str) -> Option<TypeId> {
		let attrname = &contents[rhs.byte_range()];
		let lhs = _TR!(lhsid);
		if let Type::Union(types) = lhs {
			let types = (types.iter()).filter(|&&tid| is_record_or_unknown(_TR!(tid)));
			return self.known(types.map(|&tid| self.type_of_attribute_on(tid, rhs, scope, contents)));
		}
		match &contents[rhs.byte_range()] {
			"env" if matches!(lhs, Type::Model(..) | Type::HttpRequest) => Some(Type::Env),
			"__class__" if matches!(lhs, Type::Model(..)) => Some(lhs.clone()),
			"website" if matches!(lhs, Type::HttpRequest) => Some(Type::Model("website".into())),
			"ref" if matches!(lhs, Type::Env) => Some(Type::RefFn),
			"user" if matches!(lhs, Type::Env) => Some(Type::Model("res.users".into())),
			"company" | "companies" if matches!(lhs, Type::Env) => Some(Type::Model("res.company".into())),
			"uid" if matches!(lhs, Type::Env) => Some(Type::PyBuiltin("int".into())),
			"lang" if matches!(lhs, Type::Env) => {
				Some(Type::Union(vec![_T!(Type::PyBuiltin("str".into())), _T!(Type::None)]))
			}
			"su" if matches!(lhs, Type::Env) => Some(Type::PyBuiltin("bool".into())),
			"cr" if matches!(lhs, Type::Env) => Some(Type::PyBuiltin("Cursor".into())),
			"context" if matches!(lhs, Type::Env) => Some(Type::PyBuiltin("dict".into())),
			"mapped" | "grouped" | "_read_group" | "read" => {
				let model = self.try_resolve_model(lhs, scope)?;
				Some(Type::Method(model, attrname.into()))
			}
			dict_method @ ("items" | "get") if lhs.is_dictlike() => Some(Type::PythonMethod(lhsid, dict_method.into())),
			func if FORM_METHODS.contains(func) => self
				.try_resolve_model(lhs, scope)
				.map(|model| Type::ModelFn(_R(model).into())),
			ident if rhs.kind() == "identifier" => self.type_of_attribute(lhs, ident, scope),
			_ => None,
		}
		.map(|it| _T!(it))
	}
	#[instrument(level = "trace", skip_all, fields(attr=attr), ret)]
	pub fn type_of_attribute(&self, type_: &Type, attr: &str, scope: &Scope) -> Option<Type> {
		if let Type::Union(types) = type_ {
			let types = (types.iter().map(|&tid| _TR!(tid)))
				.filter(|type_| is_record_or_unknown(type_))
				.map(|type_| _T!(self.type_of_attribute(type_, attr, scope).unwrap_or(Type::Value)))
				.collect::<Vec<_>>();
			let type_ = _TR!(type_cache().union(types)?);
			return (*type_ != Type::Value).then(|| type_.clone());
		}
		let model = self.try_resolve_model(type_, scope)?;
		let model_entry = self.models.populate_properties(model, &[])?;
		if let Some(attr_key) = _G(attr)
			&& let Some(attr_kind) = model_entry.prop_kind(attr_key)
		{
			match attr_kind {
				PropertyInfo::Field(type_) => {
					drop(model_entry);
					if let Some(relation) = self.models.resolve_related_field(attr_key.into(), model.into()) {
						return Some(Type::Model(_R(relation).into()));
					}

					match _R(type_) {
						"Selection" | "Char" | "Text" | "Html" => Some(Type::PyBuiltin("str".into())),
						"Integer" => Some(Type::PyBuiltin("int".into())),
						"Float" | "Monetary" => Some(Type::PyBuiltin("float".into())),
						"Date" => Some(Type::PyBuiltin("date".into())),
						"Datetime" => Some(Type::PyBuiltin("datetime".into())),
						_ => None,
					}
				}
				PropertyInfo::Method => Some(Type::Method(model, attr.into())),
			}
		} else {
			if matches!(type_, Type::Model(..) | Type::HttpRequest) && attr == "env" {
				return Some(Type::Env);
			}

			if matches!(type_, Type::Model(..)) {
				return match attr {
					"id" => Some(Type::PyBuiltin("int".into())),
					"ids" => Some(Type::List(ListElement::Occupied(_T!(Type::PyBuiltin("int".into()))))),
					"display_name" => Some(Type::PyBuiltin("str".into())),
					"create_date" | "write_date" => Some(Type::PyBuiltin("datetime".into())),
					"create_uid" | "write_uid" => Some(Type::Model("res.users".into())),
					"_fields" => Some(Type::Dict(_T!(Type::PyBuiltin("str".into())), _T!["ir.model.fields"])),
					_ => None,
				};
			}

			None
		}
	}
	pub fn has_attribute(&self, type_: &Type, attr: &str, scope: &Scope) -> bool {
		(|| -> Option<()> {
			let model = self.try_resolve_model(type_, scope)?;
			let entry = self.models.populate_properties(model, &[])?;
			let attr = _G(attr)?;
			entry.prop_kind(attr).map(|_| ())
		})()
		.is_some()
	}
	/// The model of `type_`, if it can be of no other: what `try_resolve_model` takes the first of
	/// may be one of several, or not known in one case.
	pub fn sure_model(&self, type_: &Type, scope: &Scope) -> Option<ModelName> {
		let Type::Union(types) = type_ else {
			return self.try_resolve_model(type_, scope);
		};
		let mut sure = None;
		for type_ in types.iter().map(|&tid| _TR!(tid)) {
			if is_record_or_unknown(type_) {
				let model = self.sure_model(type_, scope)?;
				if sure.is_some_and(|sure| sure != model) {
					return None;
				}
				sure = Some(model);
			}
		}
		sure
	}
	/// Call this method if it's unclear whether `type_` is a [`Type::Model`] and you just want the model's name.
	pub fn try_resolve_model(&self, type_: &Type, scope: &Scope) -> Option<ModelName> {
		match type_ {
			Type::Model(model) => Some(_G(model)?.into()),
			Type::Super => self.try_resolve_model(scope.get(scope.super_.as_deref()?)?, scope),
			Type::Union(types) => {
				// Return the first model found in the union
				// This is useful for completions - we show fields from any possible model
				for tid in types {
					if let Some(model) = self.try_resolve_model(type_cache().resolve(*tid), scope) {
						return Some(model);
					}
				}
				None
			}
			_ => None,
		}
	}

	// ========== Call Hierarchy: Call Collection ==========

	/// Process a call node and add it to the call graph if we can resolve the callee.
	fn collect_call(
		&self,
		call: Node,
		scope: &Scope,
		caller: &crate::call_graph::CallableId,
		contents: &str,
		file_path: PathSymbol,
	) {
		use crate::call_graph::{CallType, CallableId};
		use crate::utils::MinLoc;

		let Some(func) = call.python_nth_named_child::<0>() else {
			return;
		};

		let call_location = MinLoc {
			path: file_path,
			range: crate::utils::span_conv(call.range()),
		};

		match func.kind() {
			"identifier" => {
				let func_name = &contents[func.byte_range()];
				// Skip "super" - it's handled as attribute call super().method()
				if func_name == "super" {
					return;
				}

				// Try to resolve as function call
				if let Some(callee) = self.resolve_function_callee(func_name, scope, file_path) {
					self.call_graph
						.add_call(Some(caller.clone()), callee, call_location, CallType::Direct);
				}
			}
			"attribute" => {
				// Method call: obj.method()
				let Some(method_node) = func.child_by_field_name("attribute") else {
					return;
				};
				let Some(obj_node) = func.child_by_field_name("object") else {
					return;
				};
				let method_name = &contents[method_node.byte_range()];

				// Check for super().method() pattern
				let is_super_call = obj_node.kind() == "call"
					&& obj_node
						.python_nth_named_child::<0>()
						.is_some_and(|id| id.kind() == "identifier" && &contents[id.byte_range()] == "super");

				if is_super_call {
					// Super call - resolve via scope.super_ and ancestors
					if let Some(callee) = self.resolve_super_callee(method_name, scope) {
						self.call_graph
							.add_call(Some(caller.clone()), callee, call_location, CallType::Super);
					}
				} else {
					// Regular method call - resolve object type
					if let Some(tid) = self.type_of(obj_node, scope, contents) {
						let type_ = type_cache().resolve(tid);
						if let Some(model) = self.try_resolve_model(type_, scope) {
							let callee = CallableId::method(_R(model), method_name);
							self.call_graph
								.add_call(Some(caller.clone()), callee, call_location, CallType::Direct);
						}
					}
				}
			}
			_ => {}
		}
	}

	/// Resolve a function name to a CallableId.
	fn resolve_function_callee(
		&self,
		name: &str,
		scope: &Scope,
		current_path: PathSymbol,
	) -> Option<crate::call_graph::CallableId> {
		use crate::call_graph::CallableId;
		use crate::model::Function;

		let func_sym: Symbol<Function> = _I(name).into();

		// 1. Check current file
		if let Some(funcs) = self.functions.get(&current_path)
			&& funcs.contains_key(&func_sym)
		{
			return Some(CallableId::function(current_path.as_string(), name));
		}

		// 2. Check imports
		if let Some(import_info) = scope.get_import(name)
			&& let Some(file_path) = self.resolve_py_module(&import_info.module_path)
		{
			let import_sym: Symbol<Function> = _I(&import_info.imported_name).into();
			if let Some((path_sym, _)) = self.functions.find_in_file(&file_path, &import_sym) {
				return Some(CallableId::function(path_sym.as_string(), &import_info.imported_name));
			}
		}

		// 3. Global search (fallback)
		if let Some((path, _)) = self.functions.find_by_name(&func_sym) {
			return Some(CallableId::function(path.as_string(), name));
		}

		None
	}

	/// Resolve a super().method() call to a CallableId.
	fn resolve_super_callee(&self, method_name: &str, scope: &Scope) -> Option<crate::call_graph::CallableId> {
		use crate::call_graph::CallableId;

		// Get the current model from scope
		let super_param = scope.super_.as_deref()?;
		let current_type = scope.get(super_param)?;

		let model_name = match current_type {
			Type::Model(name) => name.clone(),
			_ => return None,
		};

		// Look up the model to find its ancestors
		let model_key = _G(&*model_name)?;
		let entry = self.models.get(&model_key)?;

		// The first ancestor is the primary parent for super() calls
		let parent_model = entry.ancestors.first()?;
		let parent_name = _R(*parent_model);

		Some(CallableId::method(parent_name, method_name))
	}

	/// Collect calls from module-level code (outside functions/methods).
	/// This handles calls at the top level of a Python file.
	pub fn collect_module_level_calls(&self, path: PathSymbol, contents: &str, ast: &tree_sitter::Tree) {
		use crate::utils::PreTravel;

		let imports = std::sync::Arc::new(parse_imports(ast.root_node(), contents));
		let mut scope = Scope::default();
		scope.current_path = Some(path);
		scope.imports = Some(imports);

		// Traverse module-level statements
		let module = ast.root_node();

		for node in PreTravel::new(module) {
			if !node.is_named() {
				continue;
			}

			// Skip function and class definitions - they have their own scope
			if matches!(
				node.kind(),
				"function_definition" | "class_definition" | "decorated_definition"
			) {
				continue;
			}

			// For call expressions at module level, collect them with no caller
			if node.kind() == "call" {
				// Check if this call is at module level (not inside a function/class)
				let is_module_level = {
					let mut current = node;
					let mut at_module_level = true;
					while let Some(parent) = current.parent() {
						if matches!(parent.kind(), "function_definition" | "class_definition") {
							at_module_level = false;
							break;
						}
						current = parent;
					}
					at_module_level
				};

				if is_module_level {
					self.collect_call_optional_caller(node, &scope, None, contents, path);
				}
			}
		}
	}

	/// Process a call node with an optional caller (for module-level calls).
	fn collect_call_optional_caller(
		&self,
		call: Node,
		scope: &Scope,
		caller: Option<&crate::call_graph::CallableId>,
		contents: &str,
		file_path: PathSymbol,
	) {
		use crate::call_graph::{CallType, CallableId};
		use crate::utils::MinLoc;

		let Some(func) = call.python_nth_named_child::<0>() else {
			return;
		};

		let call_location = MinLoc {
			path: file_path,
			range: crate::utils::span_conv(call.range()),
		};

		match func.kind() {
			"identifier" => {
				let func_name = &contents[func.byte_range()];
				if func_name == "super" {
					return;
				}

				if let Some(callee) = self.resolve_function_callee(func_name, scope, file_path) {
					self.call_graph
						.add_call(caller.cloned(), callee, call_location, CallType::Direct);
				}
			}
			"attribute" => {
				let Some(method_node) = func.child_by_field_name("attribute") else {
					return;
				};
				let Some(obj_node) = func.child_by_field_name("object") else {
					return;
				};
				let method_name = &contents[method_node.byte_range()];

				// At module level, we likely have things like odoo.api calls
				// Try to resolve the object type
				if let Some(tid) = self.type_of(obj_node, scope, contents) {
					let type_ = type_cache().resolve(tid);
					if let Some(model) = self.try_resolve_model(type_, scope) {
						let callee = CallableId::method(_R(model), method_name);
						self.call_graph
							.add_call(caller.cloned(), callee, call_location, CallType::Direct);
					}
				}
			}
			_ => {}
		}
	}

	#[inline]
	pub fn type_display(&self, type_: TypeId) -> Option<String> {
		self.type_display_indent(type_, 0)
	}
	fn type_display_indent(&self, type_: TypeId, indent: usize) -> Option<String> {
		match _TR!(type_) {
			Type::Dict(lhs, rhs) => {
				let lhs = self.type_display_indent(*lhs, indent);
				let lhs = lhs.as_deref().unwrap_or("...");
				let rhs = self.type_display_indent(*rhs, indent);
				let rhs = rhs.as_deref().unwrap_or("...");
				Some(fomat! { "dict[" (lhs) ", " (rhs) "]" })
			}
			Type::DictBag(properties) => {
				let preindent = " ".repeat(indent + 2);
				let empty_properties = properties.is_empty();
				let properties_fragment = fomat! {
					for (key, value) in properties.splay() {
						(preindent)
						match key {
							DictKey::String(key) => { "\"" (key) "\"" }
							DictKey::Type(key) if key.is_dictlike() => { "{...}" }
							DictKey::Type(key) => { (self.type_display_indent(*key, indent + 2).as_deref().unwrap_or("...")) }
						} ": " (self.type_display_indent(*value, indent + 2).as_deref().unwrap_or("..."))
					} sep { ",\n" }
				};
				let unindent = " ".repeat(indent);
				Some(fomat! {
					if !empty_properties {
						"{\n" (properties_fragment) "\n" (unindent) "}"
					} else {
						"{}"
					}
				})
			}
			Type::PyBuiltin(builtin) => Some(builtin.as_str().into()),
			Type::List(slot) => {
				let slot = match slot {
					ListElement::Vacant => None,
					ListElement::Occupied(slot) => self.type_display_indent(*slot, indent),
				};
				Some(match slot {
					Some(slot) => format!("list[{slot}]"),
					None => "list".into(),
				})
			}
			Type::Env => Some("Environment".into()),
			Type::Model(model) => Some(format!(r#"Model["{model}"]"#)),
			Type::Tuple(items) => Some(fomat! {
				"tuple["
				for item in items {
					(self.type_display_indent(*item, indent).as_deref().unwrap_or("..."))
				} sep { ", " }
				"]"
			}),
			Type::Iterable(output) => {
				let output = output.and_then(|inner| self.type_display_indent(inner, indent));
				let output = output.as_deref().unwrap_or("...");
				Some(format!("Iterable[{output}]"))
			}
			Type::Union(types) => {
				let mut parts: Vec<String> = types
					.iter()
					.filter_map(|t| self.type_display_indent(*t, indent))
					.collect();
				if parts.is_empty() {
					None
				} else {
					// Sort for canonical representation (deterministic output)
					parts.sort();
					Some(parts.join(" | "))
				}
			}
			Type::Method(model, method) => Some(format!("Method[{}, {}]", _R(model), method)),
			Type::Function(path, name) => Some(format!("Function[{}, {}]", path, _R(name))),
			Type::None => Some("None".into()),
			Type::RefFn | Type::ModelFn(_) | Type::Super | Type::HttpRequest | Type::Value | Type::PythonMethod(..) => {
				if cfg!(debug_assertions) {
					Some(format!("{type_:?}"))
				} else {
					None
				}
			}
		}
	}
	/// Iterates depth-first over `node` using [`PreTravel`]. Automatically calls [`Scope::exit`] at suitable points.
	///
	/// [`ControlFlow::Continue`] accepts a boolean to indicate whether [`Scope::enter`] was called.
	///
	/// To accumulate bindings into a scope, use [`Index::build_scope`].
	pub fn walk_scope<T>(
		node: Node,
		scope: Option<Scope>,
		mut step: impl FnMut(&mut Scope, Node) -> ControlFlow<Option<T>, bool>,
	) -> (Scope, Option<T>) {
		let mut scope = scope.unwrap_or_default();
		let mut scope_ends = vec![];
		for node in PreTravel::new(node) {
			if !node.is_named() {
				continue;
			}
			while let Some(&end) = scope_ends.last()
				&& node.start_byte() > end
			{
				scope.exit();
				scope_ends.pop();
			}
			match step(&mut scope, node) {
				ControlFlow::Break(value) => return (scope, value),
				ControlFlow::Continue(entered) => {
					if entered {
						scope_ends.push(node.end_byte());
					}
				}
			}
		}
		(scope, None)
	}
	/// Resolves the return type of a method as well as populating its arguments and docstring.
	///
	/// `parameters` can be provided using [`Index::prepare_call_scope`].  
	#[instrument(level = "trace", ret, skip(self, model), fields(model = _R(model)))]
	pub fn eval_method_rtype(
		&self,
		method: Symbol<Method>,
		model: Spur,
		parameters: Option<(Vec<ImStr>, Scope)>,
	) -> Option<TypeId> {
		_ = self.models.populate_properties(model.into(), &[]);
		let mut model_entry = self.models.try_get_mut(&model).expect(format_loc!("deadlock"))?;
		let method_obj = model_entry.methods.as_mut()?.get_mut(&method)?;

		let _evaluating = Evaluating::enter(Callable::Method(model, method))?;

		let (argnames, mut scope) = parameters.unwrap_or_default();
		// Models that inherit a method may share it, and with it what it returned.
		let cache_key = core::iter::once(_T!(Type::Model(_R(model).into())))
			.chain((argnames.into_iter()).map(|arg| _T!(scope.get(&*arg).cloned().unwrap_or(Type::Value))))
			.collect::<Vec<_>>();
		if let Some(tid) = method_obj.eval_cache.get(&cache_key) {
			drop(model_entry);
			return Some(tid);
		}

		// `model_entry` must be gone before the types below are resolved: that locks models too.
		let location = method_obj.locations.first().cloned();
		drop(model_entry);
		let location = location?;

		let source = self.parsed_file(&location.path.to_path())?;
		let end_offset: ByteOffset = rope_conv(location.range.end, source.rope.slice(..));
		let ast = &source.tree;
		let contents = String::from(&source.rope);

		/// Checks if a return statement belongs to the given function scope,
		/// not to a nested function definition.
		fn is_return_in_function(return_node: Node, fn_scope: Node) -> bool {
			let mut current = return_node;
			while let Some(parent) = current.parent() {
				if parent.id() == fn_scope.id() {
					return true;
				}
				// If we hit another function_definition before our target, this return belongs to it
				if parent.kind() == "function_definition" && parent.id() != fn_scope.id() {
					return false;
				}
				current = parent;
			}
			false
		}

		let (_, fn_scope, self_param) = determine_scope(ast.root_node(), &contents, end_offset.0)?;
		let self_model = Type::Model(_R(model).into());
		scope.super_ = Some(self_param.into());
		scope.insert(self_param.to_string(), self_model.clone());
		scope.current_path = Some(location.path);

		// Parse imports for resolving function calls
		let imports = std::sync::Arc::new(parse_imports(ast.root_node(), &contents));
		scope.imports = Some(imports);

		let offset = fn_scope.end_byte();

		// Create caller ID for call graph
		let caller = crate::call_graph::CallableId::method(_R(model), _R(method));
		let call_path = location.path;

		// An explicit declaration (annotation or `@api.returns`) takes precedence over inference.
		let declared = declared_rtype(fn_scope, &contents, &self_model);

		// Collect ALL return types instead of breaking on the first one
		let mut return_types: Vec<TypeId> = Vec::new();

		let _ = Self::walk_scope(fn_scope, Some(scope), |scope, node| {
			let entered = self
				.build_scope(scope, node, offset, &contents)
				.map_break(|_| None::<()>)?;

			if declared.is_none()
				&& node.kind() == "return_statement"
				&& is_return_in_function(node, fn_scope)
				&& let Some(child) = node.python_nth_named_child::<0>()
				&& let Some(type_) = self.type_of(child, scope, &contents)
			{
				return_types.push(self.outside_of(type_, scope));
			}

			// Collect calls for call hierarchy
			if node.kind() == "call" && is_return_in_function(node, fn_scope) {
				self.collect_call(node, scope, &caller, &contents, call_path);
			}

			ControlFlow::Continue(entered)
		});

		let mut model = self.models.try_get_mut(&model).expect(format_loc!("deadlock"))?;
		let method = model.methods.as_mut()?.get_mut(&method)?;
		let method = Arc::make_mut(method);

		let docstring = Self::parse_method_docstring(fn_scope, &contents)
			.map(|doc| ImStr::from(Method::postprocess_docstring(doc)));
		method.docstring = docstring;

		// Unify all return types into a single type (potentially a Union)
		let tid = match declared {
			Some(type_) => Some(_T!(type_)),
			None => type_cache().union(return_types),
		};
		if let Some(tid) = tid {
			method.eval_cache.insert(cache_key, tid);
			Some(tid)
		} else {
			None
		}
	}
	/// What a `type_` returned from `scope` is outside of it, where there is no such `super()`.
	fn outside_of(&self, type_: TypeId, scope: &Scope) -> TypeId {
		match _TR!(type_) {
			Type::Union(_) => type_,
			known => (self.try_resolve_model(known, scope)).map_or(type_, |model| _T!(Type::Model(_R(model).into()))),
		}
	}
	/// Evaluates the return type of a module-level function.
	#[instrument(level = "trace", ret, skip(self), fields(func = _R(func), path = %path))]
	pub fn eval_function_rtype(&self, func: Symbol<crate::model::Function>, path: PathSymbol) -> Option<TypeId> {
		let funcs = self.functions.get(&path)?;
		let func_obj = funcs.get(&func)?;

		let _evaluating = Evaluating::enter(Callable::Function(path, func))?;

		let location = func_obj.location.clone();
		drop(funcs);

		// Check cache first
		let empty_key: Vec<TypeId> = vec![];
		if let Some(funcs) = self.functions.get(&path)
			&& let Some(func_obj) = funcs.get(&func)
			&& let Some(tid) = func_obj.eval_cache.get(&empty_key)
		{
			return Some(tid);
		}

		let source = self.parsed_file(&location.path.to_path())?;
		let ast = &source.tree;
		let contents = String::from(&source.rope);

		// Find the function definition node
		// Use end_offset - 1 to ensure we're inside the function body, not at the very end
		let end_offset: ByteOffset = rope_conv(location.range.end, source.rope.slice(..));
		let search_offset = end_offset.0.saturating_sub(1);
		let fn_scope_start = ast
			.root_node()
			.descendant_for_byte_range(search_offset, search_offset)?;

		// Walk up to find the function_definition
		let fn_scope = {
			let mut node = fn_scope_start;
			loop {
				if node.kind() == "function_definition" {
					break node;
				}
				let Some(parent) = node.parent() else {
					trace!("eval_function_rtype: no parent, couldn't find function_definition");
					return None;
				};
				node = parent;
			}
		};

		/// Checks if a return statement belongs to the given function scope,
		/// not to a nested function definition.
		fn is_return_in_function(return_node: Node, fn_scope: Node) -> bool {
			let mut current = return_node;
			while let Some(parent) = current.parent() {
				if parent.id() == fn_scope.id() {
					return true;
				}
				if parent.kind() == "function_definition" && parent.id() != fn_scope.id() {
					return false;
				}
				current = parent;
			}
			false
		}

		let mut scope = Scope::default();
		scope.current_path = Some(path);

		// Parse imports for resolving function calls
		let imports = std::sync::Arc::new(parse_imports(ast.root_node(), &contents));
		scope.imports = Some(imports);

		// Parse function parameters into scope
		if let Some(params) = fn_scope.child_by_field_name("parameters") {
			let mut cursor = params.walk();
			for param in params.named_children(&mut cursor) {
				if param.kind() == "identifier" {
					let name = &contents[param.byte_range()];
					scope.insert(name.to_string(), Type::Value);
				} else if param.kind() == "default_parameter"
					&& let Some(name_node) = param.python_nth_named_child::<0>()
				{
					let name = &contents[name_node.byte_range()];
					// Try to infer type from default value
					if let Some(value_node) = param.python_nth_named_child::<1>()
						&& let Some(type_) = self.type_of(value_node, &scope, &contents)
						&& *_TR!(type_) != Type::None
					{
						scope.insert(name.to_string(), type_cache().resolve(type_).clone());
					} else {
						scope.insert(name.to_string(), Type::Value);
					}
				}
			}
		}

		let offset = fn_scope.end_byte();

		// Create caller ID for call graph
		let caller = crate::call_graph::CallableId::function(path.as_string(), _R(func));
		let call_path = path;

		// Collect ALL return types
		let mut return_types: Vec<TypeId> = Vec::new();

		let _ = Self::walk_scope(fn_scope, Some(scope), |scope, node| {
			let entered = self
				.build_scope(scope, node, offset, &contents)
				.map_break(|_| None::<()>)?;

			if node.kind() == "return_statement"
				&& is_return_in_function(node, fn_scope)
				&& let Some(child) = node.python_nth_named_child::<0>()
				&& let Some(type_) = self.type_of(child, scope, &contents)
			{
				return_types.push(self.outside_of(type_, scope));
			}

			// Collect calls for call hierarchy
			if node.kind() == "call" && is_return_in_function(node, fn_scope) {
				self.collect_call(node, scope, &caller, &contents, call_path);
			}

			ControlFlow::Continue(entered)
		});

		// Cache and return the result
		let result = type_cache().union(return_types);
		if let Some(tid) = result
			&& let dashmap::try_result::TryResult::Present(mut funcs) = self.functions.try_get_mut(&path)
			&& let Some(func_arc) = funcs.get_mut(&func)
		{
			let func_obj = Arc::make_mut(func_arc);
			func_obj.eval_cache.insert(empty_key, tid);
		}

		result
	}

	/// `pattern` is `(identifier | pattern_list | tuple_pattern)`, the `a, b` in `for a, b in ...`.
	/// Binds the names in `pattern`, the target of an assignment or a loop, to a value of type
	/// `tid`. If that is not known, neither is what they are from here on.
	fn bind(&self, pattern: Node, tid: Option<TypeId>, scope: &mut Scope, contents: &str) {
		match pattern.kind() {
			"identifier" => {
				let name = &contents[pattern.byte_range()];
				// `env = api.Environment(..)`: known by their names
				if tid.is_some() || !matches!(name, "env" | "request") {
					scope.insert(name.to_string(), tid.map_or(Type::Value, |tid| _TR!(tid).clone()));
				}
			}
			"list_splat_pattern" => {
				if let Some(rest) = pattern.python_nth_named_child::<0>() {
					self.bind(rest, None, scope, contents);
				}
			}
			"pattern_list" | "tuple_pattern" | "list_pattern" => {
				let mut each = match tid.map(|tid| _TR!(tid)) {
					Some(Type::Tuple(types)) => Ok(types.iter()),
					_ => Err(tid.and_then(|tid| self.type_of_iterable(tid))),
				};
				for child in pattern.named_children(&mut pattern.walk()) {
					let tid = match &mut each {
						Ok(types) => types.next().copied(),
						// the same type for all of them
						Err(tid) => *tid,
					};
					if child.kind() == "list_splat_pattern" {
						each = Err(None);
					}
					self.bind(child, tid, scope, contents);
				}
			}
			// an attribute, an item
			_ => {}
		}
	}
	fn parse_method_docstring<'out>(fn_scope: Node, contents: &'out str) -> Option<&'out str> {
		let block = fn_scope.child_by_field_name("body")?;
		dig!(block, expression_statement.string.string_content[1]).map(|node| &contents[node.byte_range()])
	}
}

/// Returns `(self_type, fn_scope, self_param)`.
///
/// `fn_scope` is customarily a `function_definition` node.
#[instrument(level = "trace", skip_all, ret)]
fn declared_rtype(fn_scope: Node, contents: &str, self_model: &Type) -> Option<Type> {
	if returns_self_decorator(fn_scope, contents) {
		return Some(self_model.clone());
	}
	type_from_annotation(fn_scope.child_by_field_name("return_type")?, contents, self_model)
}

fn returns_self_decorator(fn_scope: Node, contents: &str) -> bool {
	let Some(decorated) = fn_scope.parent().filter(|node| node.kind() == "decorated_definition") else {
		return false;
	};
	decorated
		.named_children(&mut decorated.walk())
		.filter(|node| node.kind() == "decorator")
		.filter_map(|decorator| dig!(decorator, call))
		.any(|call| {
			dig!(call, attribute.identifier[1]).is_some_and(|name| &contents[name.byte_range()] == "returns")
				&& dig!(call, [1].string.string_content[1]).is_some_and(|arg| &contents[arg.byte_range()] == "self")
		})
}

fn type_from_annotation(annotation: Node, contents: &str, self_model: &Type) -> Option<Type> {
	match annotation.kind() {
		"type" => type_from_annotation(annotation.python_nth_named_child::<0>()?, contents, self_model),
		"identifier" | "attribute" => match contents[annotation.byte_range()].rsplit('.').next()? {
			"Self" => Some(self_model.clone()),
			builtin @ ("bool" | "int" | "float" | "str" | "bytes" | "date" | "datetime") => {
				Some(Type::PyBuiltin(builtin.into()))
			}
			_ => None,
		},
		"union_type" | "binary_operator" => annotation
			.named_children(&mut annotation.walk())
			.find_map(|operand| type_from_annotation(operand, contents, self_model)),
		"generic_type" => {
			let generic = annotation.python_nth_named_child::<0>()?;
			let arguments = annotation
				.python_nth_named_child::<1>()
				.filter(|node| node.kind() == "type_parameter")
				.map(|parameters| {
					parameters
						.named_children(&mut parameters.walk())
						.map(|argument| match type_from_annotation(argument, contents, self_model) {
							Some(type_) => _T!(type_),
							None => _T!(Type::Value),
						})
						.collect::<Vec<_>>()
				})
				.unwrap_or_default();
			match contents[generic.byte_range()].rsplit('.').next()? {
				"list" | "set" | "frozenset" => Some(Type::List(match arguments.first() {
					Some(element) => ListElement::Occupied(*element),
					None => ListElement::Vacant,
				})),
				"Iterable" | "Iterator" | "Sequence" => Some(Type::Iterable(arguments.first().copied())),
				"dict" if arguments.len() == 2 => Some(Type::Dict(arguments[0], arguments[1])),
				"tuple" => Some(Type::Tuple(arguments)),
				"Optional" => arguments.first().map(|inner| _TR!(*inner).clone()),
				_ => None,
			}
		}
		_ => None,
	}
}

fn is_method_of_class(node: Node) -> bool {
	let owner = match node.parent() {
		Some(parent) if parent.kind() == "decorated_definition" => parent.parent(),
		parent => parent,
	};
	owner.is_some_and(|block| {
		block.kind() == "block" && block.parent().is_some_and(|parent| parent.kind() == "class_definition")
	})
}

fn model_name_of_class<'node>(class: Node<'node>, contents: &str) -> Option<Node<'node>> {
	let body = class.child_by_field_name("body")?;
	body.named_children(&mut body.walk())
		.filter_map(|statement| dig!(statement, assignment))
		.find_map(|assignment| {
			let name = assignment.python_nth_named_child::<0>()?;
			if !matches!(&contents[name.byte_range()], "_name" | "_inherit") {
				return None;
			}
			let value = assignment.child_by_field_name("right")?;
			match value.kind() {
				"string" => Some(value),
				"list" => dig!(value, string),
				_ => None,
			}
		})
}

fn deepest_node_at<'node>(node: Node<'node>, offset: usize) -> Node<'node> {
	let mut deepest = node;
	'descend: loop {
		for child in deepest.named_children(&mut deepest.walk()) {
			if child.byte_range().contains_end(offset) {
				deepest = child;
				continue 'descend;
			}
		}
		return deepest;
	}
}

pub fn function_parameters(function: Node<'_>, contents: &str) -> Option<Box<[FunctionParam]>> {
	// python parameters can be delineated by three separators:
	// - parameters before `/` are positional only (`positional_separator`)
	// - parameters between `/` and `*` can be either positional or named
	// - a catch-all positional `*args` (`keyword_separator` or `list_splat_pattern`)
	// - parameters after `*` and before `**` are named (`default_parameter`)
	// - a catch-all named `**kwargs` (`dictionary_splat_pattern` only)
	let params = function.child_by_field_name("parameters")?;
	let mut cursor = params.walk();
	Some(
		params
			.named_children(&mut cursor)
			.skip(1)
			.filter_map(|param| {
				Some(match param.kind() {
					"identifier" => FunctionParam::Param(ImStr::from(&contents[param.byte_range()])),
					"positional_separator" => FunctionParam::PosEnd,
					"keyword_separator" => FunctionParam::EitherEnd(None),
					"list_splat_pattern" => FunctionParam::EitherEnd(Some(ImStr::from(
						&contents[param.python_nth_named_child::<0>()?.byte_range()],
					))),
					"dictionary_splat_pattern" => FunctionParam::Kwargs("kwargs".into()),
					"default_parameter" => {
						let name = param.python_nth_named_child::<0>()?;
						FunctionParam::Named(ImStr::from(&contents[name.byte_range()]))
					}
					_ => return None,
				})
			})
			.collect(),
	)
}

/// Whether an attribute may be read of a `type_` as of a record: not of a string, nor of `None`.
fn is_record_or_unknown(type_: &Type) -> bool {
	!matches!(
		type_,
		Type::None
			| Type::PyBuiltin(_)
			| Type::Dict(..)
			| Type::DictBag(_)
			| Type::List(_)
			| Type::Tuple(_)
			| Type::Iterable(_)
	)
}

/// Whether `function` is in another one, not only in a class there.
fn is_nested_function(function: Node<'_>) -> bool {
	let mut outer = function.parent();
	while let Some(node) = outer {
		match node.kind() {
			"function_definition" => return true,
			"class_definition" => return false,
			_ => outer = node.parent(),
		}
	}
	false
}

/// The union of both types; one that is not known may be anything.
fn either_type(a: Option<TypeId>, b: Option<TypeId>) -> Option<TypeId> {
	a.or(b)?;
	type_cache().union([a, b].map(|type_| type_.unwrap_or_else(|| _T!(Type::Value))))
}

/// Whether `name`, an identifier in the patterns of a `case`, is bound to what it stands for.
fn is_capture(name: Node<'_>) -> bool {
	let Some(outer) = name.parent() else { return false };
	match outer.kind() {
		"as_pattern" | "splat_pattern" => true,
		// `Status.DONE`, `Point(..)`
		"dotted_name" => {
			outer.named_child_count() == 1 && !(outer.parent()).is_some_and(|outer| outer.kind() == "class_pattern")
		}
		_ => false,
	}
}

/// If `block` may or may not have run before the code at `offset`: whether that code cannot come
/// after it. It is then in another branch, or this one ends in a `return`.
fn branch_before(block: Node<'_>, offset: usize) -> Option<bool> {
	let clause = block.parent()?;
	let statement = match clause.kind() {
		"if_statement" | "while_statement" | "for_statement" | "try_statement" => clause,
		"elif_clause" | "else_clause" | "except_clause" | "except_group_clause" => clause.parent()?,
		// (match_statement (block (case_clause (block))))
		"case_clause" => clause.parent()?.parent()?,
		_ => return None,
	};
	if block.byte_range().contains_end(offset) {
		return None;
	}
	let within = statement.byte_range().contains_end(offset);
	if statement.kind() != "try_statement" {
		let other_branch = within && matches!(statement.kind(), "if_statement" | "match_statement");
		return Some(other_branch || leaves(block, offset));
	}
	let catches = |clause: Node| matches!(clause.kind(), "except_clause" | "except_group_clause");
	let clauses = statement.named_children(&mut statement.walk()).collect::<Vec<_>>();
	let clause_at = (clauses.iter()).find(|clause| within && clause.byte_range().contains_end(offset));
	match clause_at.map(|clause| clause.kind()) {
		Some("finally_clause") => Some(false),
		// the exception was raised in the block of the `try`, by any of its statements
		Some("except_clause" | "except_group_clause") => Some(clause != statement),
		// no exception was raised
		Some(_) => catches(clause).then_some(true),
		None if leaves(block, offset) => Some(true),
		None if catches(clause) => Some(false),
		None => {
			let all_leave = (clauses.iter().filter(|&&clause| catches(clause))).all(|clause| {
				(clause.named_children(&mut clause.walk()).last()).is_some_and(|block| leaves(block, offset))
			});
			(!all_leave).then_some(false)
		}
	}
}

/// Whether the code at `offset`, further down than `block`, is not what comes after it.
fn leaves(block: Node<'_>, offset: usize) -> bool {
	let last = (block.named_children(&mut block.walk()))
		.filter(|statement| statement.kind() != "comment")
		.last();
	let Some(last) = last else { return false };
	match last.kind() {
		"return_statement" | "raise_statement" => true,
		// whichever branch it takes
		"if_statement" => {
			let clauses = last.named_children(&mut last.walk()).collect::<Vec<_>>();
			let blocks = (clauses.iter()).filter_map(|clause| match clause.kind() {
				"block" => Some(*clause),
				"elif_clause" | "else_clause" => clause.named_children(&mut clause.walk()).last(),
				_ => None,
			});
			clauses.iter().any(|clause| clause.kind() == "else_clause")
				&& blocks.into_iter().all(|block| leaves(block, offset))
		}
		// to further down in the loop only
		"continue_statement" | "break_statement" => (core::iter::successors(block.parent(), |node| node.parent()))
			.find(|node| matches!(node.kind(), "for_statement" | "while_statement"))
			.is_some_and(|around| around.byte_range().contains_end(offset)),
		_ => false,
	}
}

/// The function around `offset` that is in no other and in no class: a hook, the `migrate` of a
/// script.
fn plain_function_at(node: Node<'_>, offset: usize) -> Option<Node<'_>> {
	let mut function = None;
	let mut outer = Some(deepest_node_at(node, offset));
	while let Some(current) = outer {
		match current.kind() {
			"function_definition" => function = Some(current),
			"class_definition" => return None,
			_ => {}
		}
		outer = current.parent();
	}
	function
}

pub fn determine_scope<'out, 'node>(
	node: Node<'node>,
	contents: &'out str,
	offset: usize,
) -> Option<(Option<Node<'node>>, Node<'node>, &'out str)> {
	let (class, method, self_param) = method_at(node, contents, offset)?;
	Some((model_name_of_class(class, contents), method, self_param))
}

/// The class and method around `offset`, and what the method calls `self`. Goes down from `node`
/// once: looking for the parent of a node does so for each.
fn method_at<'out, 'node>(
	node: Node<'node>,
	contents: &'out str,
	offset: usize,
) -> Option<(Node<'node>, Node<'node>, &'out str)> {
	let mut path = vec![];
	// `node` may be part of a class itself
	let mut outer = node.parent();
	while let Some(parent) = outer {
		path.insert(0, parent);
		outer = parent.parent();
	}
	path.push(node);
	'descend: while let Some(&deepest) = path.last() {
		for child in deepest.named_children(&mut deepest.walk()) {
			if child.byte_range().contains_end(offset) {
				path.push(child);
				continue 'descend;
			}
		}
		break;
	}
	let (class, method) = (0..path.len()).rev().find_map(|at| {
		let owner = path[..at]
			.iter()
			.rposition(|node| node.kind() != "decorated_definition")?;
		let class = path[..owner].last()?;
		(path[at].kind() == "function_definition"
			&& path[owner].kind() == "block"
			&& class.kind() == "class_definition")
			.then_some((*class, path[at]))
	})?;
	let self_param = dig!(method, :parameters.identifier)?;
	Some((class, method, &contents[self_param.byte_range()]))
}

#[cfg(test)]
mod tests {

	use pretty_assertions::assert_eq;
	use ropey::Rope;
	use tower_lsp_server::ls_types::Position;

	use crate::analyze::{DictKey, Type, type_cache};
	use crate::index::_I;
	use crate::utils::{ByteOffset, python_parser, rope_conv};
	use crate::{index::Index, test_utils::cases::foo::prepare_foo_index};

	#[test]
	fn test_determine_scope() {
		let mut parser = python_parser();
		let contents = r#"
class Foo(models.Model):
	_name = 'foo'
	def scope(self):
		pass
"#;
		let ast = parser.parse(contents, None).unwrap();
		let rope = Rope::from(contents);
		let fn_start: ByteOffset = rope_conv(Position { line: 3, character: 1 }, rope.slice(..));
		let fn_scope = ast
			.root_node()
			.named_descendant_for_byte_range(fn_start.0, fn_start.0)
			.unwrap();
		super::determine_scope(ast.root_node(), contents, fn_start.0)
			.unwrap_or_else(|| panic!("{}", fn_scope.to_sexp()));
	}

	#[test]
	fn test_resolve_method_returntype() {
		let index = Index {
			models: prepare_foo_index(),
			..Default::default()
		};

		assert_eq!(
			index.eval_method_rtype(_I("test").into(), _I("bar"), None),
			Some(type_cache().get_or_intern(Type::Model("foo".into())))
		)
	}

	#[test]
	fn test_super_analysis() {
		let index = Index {
			models: prepare_foo_index(),
			..Default::default()
		};

		assert_eq!(
			index.eval_method_rtype(_I("test").into(), _I("quux"), None),
			Some(type_cache().get_or_intern(Type::Model("foo".into())))
		);
	}

	#[test]
	fn test_scope_prep() {
		let index = Index {
			models: prepare_foo_index(),
			..Default::default()
		};

		let test_identity_ret = index
			.eval_method_rtype(_I("test_identity").into(), _I("quux"), None)
			.unwrap();
		let Type::DictBag(props) = _TR!(test_identity_ret) else {
			panic!("not a DictBag!");
		};

		assert_eq!(
			props.splay(),
			[
				(DictKey::String("int".into()), _T!(Type::Value)), // intentional, we aren't saving the default exprs yet
				(DictKey::String("self".into()), _T!(Type::Model("quux".into()))),
			],
		)
	}
}

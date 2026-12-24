use std::{
	borrow::Borrow,
	collections::{HashMap, HashSet},
	fmt::Debug,
	iter::FusedIterator,
	sync::Arc,
};

use tracing::instrument;

use super::{ListElement, Type, type_cache};
use crate::ImStr;
use crate::prelude::PathSymbol;

/// Information about an imported symbol.
#[derive(Debug, Clone)]
pub struct ImportInfo {
	/// The module path (e.g., "odoo.addons.sale.models.order")
	pub module_path: String,
	/// The original name of the imported symbol
	pub imported_name: String,
}

/// Map of local import names to their import info.
pub type ImportMap = HashMap<String, ImportInfo>;

/// The current environment, populated from the AST statement by statement.
#[derive(Default, Clone)]
pub struct Scope {
	variables: HashMap<String, Type>,
	pub parent: Option<Box<Scope>>,
	/// TODO: Allow super(_, \<self>)
	pub super_: Option<ImStr>,
	/// The current file path, used for resolving module-level functions.
	pub current_path: Option<PathSymbol>,
	/// Import map for the current file, shared across all scopes.
	pub imports: Option<Arc<ImportMap>>,
	/// The method the scope is of, if its class is no model.
	pub(super) own_method: Option<Arc<OwnMethod>>,
	/// Whether what is bound here may hold after it: in a branch or a loop, unlike a function.
	branch: bool,
	/// The branches of the `if` or `match` this is the scope of, as far as they have been left.
	choice: Option<Choice>,
}

/// Branches of which at most one runs.
#[derive(Clone)]
struct Choice {
	/// What each binds, but for those nothing comes after.
	branches: Vec<HashMap<String, Type>>,
	/// Whether one of them runs for sure.
	exhaustive: bool,
}

/// A method and its class, both by their bytes in the file.
pub(super) struct OwnMethod {
	pub self_param: ImStr,
	pub method: core::ops::Range<usize>,
	pub class: core::ops::Range<usize>,
}

impl Debug for Scope {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_tuple("Scope").field(&"..").finish()
	}
}

impl Scope {
	pub fn new(parent: Option<Scope>) -> Self {
		Self {
			parent: parent.map(Box::new),
			..Default::default()
		}
	}
	#[inline]
	pub fn get(&self, key: impl Borrow<str>) -> Option<&Type> {
		fn impl_<'me>(self_: &'me Scope, key: &str) -> Option<&'me Type> {
			self_.variables.get(key).or_else(|| self_.parent.as_ref()?.get(key))
		}
		impl_(self, key.borrow())
	}
	#[inline]
	pub fn get_mut(&mut self, key: impl Borrow<str>) -> Option<&mut Type> {
		fn impl_<'me>(self_: &'me mut Scope, key: &str) -> Option<&'me mut Type> {
			self_
				.variables
				.get_mut(key)
				.or_else(|| self_.parent.as_mut()?.get_mut(key))
		}
		impl_(self, key.borrow())
	}
	#[instrument(level = "trace", ret, skip(self))]
	pub fn insert(&mut self, key: String, value: Type) {
		self.variables.insert(key, value);
	}
	pub fn enter(&mut self, inherit_super: bool) {
		*self = Scope::new(Some(core::mem::take(self)));
		let parent = self.parent.as_ref().unwrap();
		if inherit_super {
			self.super_ = parent.super_.clone();
		}
		// Always inherit the current path and imports
		self.current_path = parent.current_path;
		self.own_method = parent.own_method.clone();
		self.imports = parent.imports.clone();
	}
	/// Enters code that may or may not have run before what comes after it.
	pub fn enter_branch(&mut self) {
		self.enter(true);
		self.branch = true;
	}
	/// Enters a statement of several branches, each of which starts from what holds before all.
	pub fn enter_choice(&mut self, exhaustive: bool) {
		self.enter(true);
		self.choice = Some(Choice {
			branches: vec![],
			exhaustive,
		});
	}
	pub fn exit(&mut self) {
		let Some(parent) = self.parent.take() else { return };
		let inner = core::mem::replace(self, *parent);
		if inner.branch
			&& let Some(choice) = &mut self.choice
		{
			choice.branches.push(inner.variables);
			return;
		}
		if inner.branch || inner.choice.is_some() {
			for (name, after) in inner.variables {
				self.may_be(name, after);
			}
		}
		let Some(Choice { branches, exhaustive }) = inner.choice else {
			return;
		};
		let names = branches.iter().flat_map(HashMap::keys).collect::<HashSet<_>>();
		for name in names {
			let mut bound = 0;
			let after = (branches.iter().filter_map(|branch| branch.get(name)))
				.inspect(|_| bound += 1)
				.cloned()
				.reduce(either);
			match after {
				Some(after) if exhaustive && bound == branches.len() => self.insert(name.clone(), after),
				Some(after) => self.may_be(name.clone(), after),
				None => {}
			}
		}
	}
	/// Says that `name` is either what it was, or `after`.
	pub fn may_be(&mut self, name: String, after: Type) {
		let type_ = match self.get(&*name) {
			Some(before) => either(before.clone(), after),
			None => after,
		};
		self.insert(name, type_);
	}
	pub fn depth(&self) -> usize {
		core::iter::successors(self.parent.as_deref(), |scope| scope.parent.as_deref()).count()
	}
	/// Iterates over the current scope and its parents.
	/// If the same variable is defined multiple times in the tree,
	/// each definition is returned from innermost to outermost.
	pub fn iter(&self) -> impl Iterator<Item = (&str, &Type)> {
		Iter {
			variables: self.variables.iter(),
			parent: self.parent.as_deref(),
		}
	}
	/// Look up an import by its local name.
	pub fn get_import(&self, name: &str) -> Option<&ImportInfo> {
		self.imports.as_ref()?.get(name)
	}
}

/// What a name is that was `before`, and is `after` if a branch has run. Both, unless one of them
/// says nothing of the records it can be: `partner = None`, `lines = []`.
fn either(before: Type, after: Type) -> Type {
	let is_nothing = |type_: &Type| matches!(type_, Type::None | Type::PyBuiltin(_) | Type::List(ListElement::Vacant));
	let is_dict = |type_: &Type| matches!(type_, Type::Dict(..) | Type::DictBag(..));
	if before == after || is_nothing(&after) && !is_nothing(&before) {
		return before;
	}
	if is_nothing(&before) || is_dict(&after) && (is_dict(&before) || before == Type::Value) {
		return after;
	}
	let cache = type_cache();
	(cache.union([before, after].map(|type_| cache.get_or_intern(type_))))
		.map_or(Type::Value, |tid| cache.resolve(tid).clone())
}

struct Iter<'a> {
	variables: std::collections::hash_map::Iter<'a, String, Type>,
	parent: Option<&'a Scope>,
}

impl FusedIterator for Iter<'_> {}

impl<'a> Iterator for Iter<'a> {
	type Item = (&'a str, &'a Type);
	fn next(&mut self) -> Option<Self::Item> {
		if let Some((key, value)) = self.variables.next() {
			return Some((key.as_str(), value));
		}

		let parent = self.parent.take()?;
		self.parent = parent.parent.as_deref();
		self.variables = parent.variables.iter();
		let (key, value) = self.variables.next()?;
		Some((key.as_str(), value))
	}
}

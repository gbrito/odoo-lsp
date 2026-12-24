use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::OnceLock;
use std::time::Duration;

use async_lsp::LanguageServer;
use async_lsp::lsp_types::*;
use futures::{StreamExt, stream::FuturesUnordered};
use odoo_lsp::prelude::*;
use pretty_assertions::{Comparison, StrComparison};
use rstest::*;
use tree_sitter::Parser;
use tree_sitter::Query;
use tree_sitter::QueryCursor;
use tree_sitter::StreamingIterator;
use ts_macros::query;

use crate::server;

use std::sync::Once;

static TRACING_INIT: Once = Once::new();

fn init_tracing() {
	TRACING_INIT.call_once(|| {
		let builder = tracing_subscriber::EnvFilter::builder();
		tracing_subscriber::fmt()
			.with_env_filter(
				builder
					.try_from_env()
					.unwrap_or_else(|_| builder.parse("warn,odoo_lsp=debug").unwrap()),
			)
			.init();
	});
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
#[timeout(Duration::from_secs(10))]
async fn fixture_test(#[files("fixtures/*")] root: PathBuf) -> ExitCode {
	let message = run_fixture(&root).await;
	if !message.is_empty() {
		eprintln!("tests failed:\n{message}");
		ExitCode::FAILURE
	} else {
		ExitCode::SUCCESS
	}
}

/// Starts a server on the fixture at `root`, checks every assertion in it and returns what failed.
async fn run_fixture(root: &Path) -> String {
	std::env::set_current_dir(root).unwrap();
	let mut server = server::setup_lsp_server(Some(2));
	init_tracing();

	_ = server
		.initialize(InitializeParams {
			workspace_folders: Some(vec![WorkspaceFolder {
				uri: Url::from_file_path(root).unwrap(),
				name: root
					.file_name()
					.map(|ostr| ostr.to_string_lossy().into_owned())
					.unwrap_or("odoo-lsp".to_string()),
			}]),
			..Default::default()
		})
		.await
		.expect("initialization failed");

	_ = server.notify::<notification::Initialized>(InitializedParams {});

	// <!> collect expected samples
	let mut expected = gather_assertions(root, TestLanguages::Python);
	expected.extend(gather_assertions(root, TestLanguages::Xml));
	expected.extend(gather_assertions(root, TestLanguages::JavaScript));
	expected.retain(|_, expected| {
		!expected.complete.is_empty()
			|| !expected.diag.is_empty()
			|| !expected.r#type.is_empty()
			|| !expected.def.is_empty()
			|| !expected.related.is_empty()
			|| !expected.symbol.is_empty()
			|| !expected.hint.is_empty()
			|| !expected.token.is_empty()
	});

	// <!> open every document first: request handlers run in parallel, so a fixture whose
	// expectations depend on modules loaded by a sibling document (e.g. auto_install)
	// would otherwise race against that sibling's `did_open`.
	let mut opened: FuturesUnordered<_> = expected
		.keys()
		.map(|path| open_document(server.clone(), path.clone()))
		.collect();
	while opened.next().await.is_some() {}
	drop(opened);

	// <!> compare and run
	let mut expected: FuturesUnordered<_> = expected
		.into_iter()
		.map(|(path, expected)| gather_expecteds(server.clone(), path, expected))
		.collect();

	let mut messages = vec![];
	while let Some(diffs) = expected.next().await {
		messages.extend(diffs);
	}

	_ = server.shutdown(()).await;
	_ = server.exit(());

	messages.join("\n").trim_ascii().to_owned()
}

/// Points the index cache at an empty directory of this test's own.
fn private_index_cache(name: &str) -> PathBuf {
	let cache = std::env::temp_dir().join(format!("odoo-lsp-test-cache-{}-{name}", std::process::id()));
	_ = std::fs::remove_dir_all(&cache);
	// the harness configures the shared test cache first, and only once
	drop(server::setup_lsp_server(None));
	odoo_lsp::index::cache::configure(Some(true), Some(cache.clone()));
	cache
}

fn cached_parts(cache: &Path) -> usize {
	// a cache that was never written to does not even exist, which globs as an error entry
	(globwalk::glob(format!("{}/**/*.bin", cache.display())).unwrap())
		.filter_map(Result::ok)
		.count()
}

/// End-to-end check that the index cache honors the `index.cache` toggle: `index_cache_disabled`
/// is the `basic` fixture's module with a `.odoo_lsp` containing `"index": { "cache": false }`.
#[rstest]
#[case::enabled("basic", true)]
#[case::disabled("index_cache_disabled", false)]
#[tokio::test(flavor = "multi_thread")]
#[timeout(Duration::from_secs(10))]
async fn index_cache_toggle(#[case] fixture: &str, #[case] expect_cached: bool) {
	let cache = private_index_cache(fixture);
	let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(fixture);

	let failures = run_fixture(&root).await;
	assert!(failures.is_empty(), "{failures}");
	assert_eq!(cached_parts(&cache) > 0, expect_cached, "in {}", cache.display());
	_ = std::fs::remove_dir_all(&cache);
}

/// A module loaded from the persistent index cache must behave exactly like a freshly indexed one.
///
/// The first server starts on a private, empty cache and therefore has to index the fixture; the
/// second one is served from what the first one stored. Both must satisfy every assertion of the
/// fixture - between them they cover models, records, templates, components and access rules.
#[rstest]
#[case("basic")]
#[case("basic_xml")]
#[case("js_completion")]
#[case("security_rules")]
#[tokio::test(flavor = "multi_thread")]
#[timeout(Duration::from_secs(20))]
async fn cached_index_is_equivalent(#[case] fixture: &str) {
	let cache = private_index_cache(fixture);
	let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(fixture);

	let cold = run_fixture(&root).await;
	assert!(cold.is_empty(), "freshly indexed:\n{cold}");
	assert!(cached_parts(&cache) > 0, "nothing was written to {}", cache.display());

	let warm = run_fixture(&root).await;
	assert!(warm.is_empty(), "served from the cache:\n{warm}");
	_ = std::fs::remove_dir_all(&cache);
}

/// End-to-end check that the built-in RELAX NG (`odoo.rng`) schema fallback
/// honors the `xml.schemaCompletions` toggle.
///
/// Both fixtures request a completion at the same `<field …/>` element-name
/// position — a spot only the schema fallback (not the semantic analyzer) can
/// complete. `xml_schema` leaves the feature at its default (enabled) and must
/// offer `field`; `xml_schema_disabled` ships a `.odoo_lsp` with
/// `"xml": { "schemaCompletions": false }` and must offer nothing there.
#[rstest]
#[case::enabled("xml_schema", true)]
#[case::disabled("xml_schema_disabled", false)]
#[tokio::test(flavor = "multi_thread")]
#[timeout(Duration::from_secs(10))]
async fn xml_schema_toggle(#[case] fixture: &str, #[case] expect_schema: bool) {
	init_tracing();
	let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(fixture);
	let mut server = server::setup_lsp_server(Some(2));

	server
		.initialize(InitializeParams {
			workspace_folders: Some(vec![WorkspaceFolder {
				uri: Url::from_file_path(&root).unwrap(),
				name: fixture.to_string(),
			}]),
			..Default::default()
		})
		.await
		.expect("initialize failed");
	_ = server.notify::<notification::Initialized>(InitializedParams {});

	let path = root.join("foo").join("data.xml");
	let uri = Url::from_file_path(&path).unwrap();
	let text = std::fs::read_to_string(&path).unwrap();
	_ = server.did_open(DidOpenTextDocumentParams {
		text_document: TextDocumentItem {
			uri: uri.clone(),
			language_id: "xml".to_string(),
			version: 1,
			text,
		},
	});

	// Line 2 (0-based), just past `<field` — the element name. Only the RNG
	// schema fallback completes here.
	let position = Position { line: 2, character: 14 };
	let completions = server
		.completion(CompletionParams {
			text_document_position: TextDocumentPositionParams {
				text_document: TextDocumentIdentifier { uri },
				position,
			},
			work_done_progress_params: Default::default(),
			partial_result_params: Default::default(),
			context: None,
		})
		.await
		.expect("completion request failed");

	let labels: Vec<String> = match completions {
		Some(CompletionResponse::List(list)) => list.items.iter().map(|it| it.label.clone()).collect(),
		Some(CompletionResponse::Array(items)) => items.iter().map(|it| it.label.clone()).collect(),
		None => vec![],
	};

	if expect_schema {
		assert!(
			labels.iter().any(|l| l == "field"),
			"schema enabled: expected `field` completion, got {labels:?}"
		);
	} else {
		assert!(
			labels.is_empty(),
			"schema disabled: expected no completions, got {labels:?}"
		);
	}

	_ = server.shutdown(()).await;
	_ = server.exit(());
}

async fn start_server(root: &Path) -> async_lsp::ServerSocket {
	init_tracing();
	let mut server = server::setup_lsp_server(Some(2));
	server
		.initialize(InitializeParams {
			workspace_folders: Some(vec![WorkspaceFolder {
				uri: Url::from_file_path(root).unwrap(),
				name: "workspace".to_string(),
			}]),
			..Default::default()
		})
		.await
		.expect("initialize failed");
	_ = server.notify::<notification::Initialized>(InitializedParams {});
	server
}

fn open(server: &mut async_lsp::ServerSocket, path: &Path) -> Url {
	let uri = Url::from_file_path(path).unwrap();
	let language_id = match path.extension().and_then(|ext| ext.to_str()) {
		Some("xml") => "xml",
		_ => "python",
	};
	_ = server.did_open(DidOpenTextDocumentParams {
		text_document: TextDocumentItem {
			uri: uri.clone(),
			language_id: language_id.to_string(),
			version: 1,
			text: std::fs::read_to_string(path).unwrap(),
		},
	});
	uri
}

/// Labels offered right after the `self.` on the last line of `path`.
async fn complete_on_self(server: &mut async_lsp::ServerSocket, uri: &Url, path: &Path) -> Vec<String> {
	let text = std::fs::read_to_string(path).unwrap();
	let line = text.lines().count() as u32 - 1;
	let character = text.lines().last().unwrap().len() as u32;
	let completions = server
		.completion(CompletionParams {
			text_document_position: TextDocumentPositionParams {
				text_document: TextDocumentIdentifier { uri: uri.clone() },
				position: Position { line, character },
			},
			work_done_progress_params: Default::default(),
			partial_result_params: Default::default(),
			context: None,
		})
		.await
		.expect("completion request failed");
	match completions {
		Some(CompletionResponse::List(list)) => list.items.into_iter().map(|it| it.label).collect(),
		Some(CompletionResponse::Array(items)) => items.into_iter().map(|it| it.label).collect(),
		None => vec![],
	}
}

/// The `checkouts` fixture holds the module `foo` twice below one root, the way a git worktree
/// next to the main checkout does. A model can only come from one of them at a time: the server
/// has to follow the file that is opened, in both directions.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
#[timeout(Duration::from_secs(20))]
async fn follows_the_opened_checkout() {
	let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/checkouts");
	let mut server = start_server(&root).await;

	let main = root.join("main/foo/models.py");
	let uri = open(&mut server, &main);
	let labels = complete_on_self(&mut server, &uri, &main).await;
	assert!(labels.contains(&"from_main".to_string()), "main: {labels:?}");
	assert!(!labels.contains(&"from_worktree".to_string()), "main: {labels:?}");

	let worktree = root.join("worktree/foo/models.py");
	let uri = open(&mut server, &worktree);
	let labels = complete_on_self(&mut server, &uri, &worktree).await;
	assert!(labels.contains(&"from_worktree".to_string()), "worktree: {labels:?}");
	assert!(!labels.contains(&"from_main".to_string()), "worktree: {labels:?}");

	// and back again, through a file that was not open before
	let other = root.join("main/foo/other.py");
	let uri = open(&mut server, &other);
	let labels = complete_on_self(&mut server, &uri, &other).await;
	assert!(labels.contains(&"from_main".to_string()), "back on main: {labels:?}");
	assert!(
		!labels.contains(&"from_worktree".to_string()),
		"back on main: {labels:?}"
	);

	_ = server.shutdown(()).await;
	_ = server.exit(());
}

/// `references` lists uses, not only definitions: of a field, of a method (from where it is
/// defined) and of an XML id, in the modules that can see them and nowhere else (`other` has a
/// field and a method of the same names on an unrelated model).
#[rstest]
#[tokio::test(flavor = "multi_thread")]
#[timeout(Duration::from_secs(20))]
async fn references_list_uses() {
	let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/references");
	let mut server = start_server(&root).await;
	let order = root.join("foo/models/order.py");
	let uri = open(&mut server, &order);
	open(&mut server, &root.join("bar/models/order.py"));
	let bar_views = root.join("bar/views/order_views.xml");
	let bar_views_uri = open(&mut server, &bar_views);

	// ref.line has an `amount` of its own: neither its definition nor its uses are listed
	let amount = [
		"bar/models/line.py:10:29",
		"bar/models/line.py:4:44",
		"bar/models/line.py:6:27",
		"bar/models/line.py:8:36",
		"bar/models/line.py:9:40",
		"bar/models/order.py:8:20",
		"bar/models/order.py:8:62",
		"bar/views/order_views.xml:4:16",
		"bar/views/variant_views.xml:10:22",
		"bar/views/variant_views.xml:4:22",
		"foo/models/order.py:3:4",
		"foo/models/order.py:6:18",
		"foo/models/order.py:9:32",
		"foo/views/order_views.xml:5:17",
	];
	assert_eq!(references(&mut server, &root, &uri, 3, 5).await, amount);
	// from a view inheriting another without naming its model
	assert_eq!(references(&mut server, &root, &bar_views_uri, 4, 17).await, amount);
	// from a model sharing the field with its siblings through their parent
	let variant_views_uri = open(&mut server, &root.join("bar/views/variant_views.xml"));
	assert_eq!(references(&mut server, &root, &variant_views_uri, 4, 22).await, amount);
	// from the strings naming it: related=, depends, mapped and a domain
	let line_uri = open(&mut server, &root.join("bar/models/line.py"));
	for (line, column) in [(4, 45), (6, 28), (8, 41), (9, 41)] {
		assert_eq!(
			references(&mut server, &root, &line_uri, line, column).await,
			amount,
			"from line.py:{line}:{column}"
		);
	}
	assert_eq!(
		definition(&mut server, &root, &bar_views_uri, 4, 17).await.as_deref(),
		Some("foo/models/order.py:3:4")
	);

	let method = references(&mut server, &root, &uri, 7, 10).await;
	assert_eq!(
		method,
		[
			"bar/models/order.py:3:4",
			"bar/models/order.py:4:16",
			"foo/models/order.py:12:13",
			"foo/models/order.py:4:34",
			"foo/models/order.py:7:4",
		]
	);
	let button = references(&mut server, &root, &uri, 11, 10).await;
	assert_eq!(button, ["foo/models/order.py:11:4", "foo/views/order_views.xml:6:18",]);

	let callers = incoming_calls(&mut server, &root, &uri, 7, 10).await;
	assert_eq!(
		callers,
		[
			"_compute_total bar/models/order.py:3:8 [4:16]",
			"action_recompute foo/models/order.py:11:8 [12:13]",
		]
	);

	let bar = root.join("bar/models/order.py");
	let bar_uri = Url::from_file_path(&bar).unwrap();
	let xml_id = references(&mut server, &root, &bar_uri, 7, 30).await;
	assert_eq!(
		xml_id,
		[
			"bar/models/order.py:7:29",
			"bar/views/order_views.xml:2:32",
			"foo/views/order_views.xml:11:32",
			"foo/views/order_views.xml:1:1",
		]
	);

	// only the id is replaced, qualified where it was written qualified
	let edits = rename(&mut server, &root, &bar_uri, 7, 30, "view_order_main").await;
	assert_eq!(
		edits,
		[
			"bar/models/order.py:7:29-7:48 foo.view_order_main",
			"bar/views/order_views.xml:2:32-2:51 foo.view_order_main",
			"foo/views/order_views.xml:11:32-11:47 view_order_main",
			"foo/views/order_views.xml:1:13-1:28 view_order_main",
		]
	);

	_ = server.shutdown(()).await;
	_ = server.exit(());
}

/// `odoo-lsp/uses`, whose folders are the `client` one of the fixture.
enum UsesRequest {}

impl request::Request for UsesRequest {
	type Params = serde_json::Value;
	type Result = Option<serde_json::Value>;
	const METHOD: &'static str = "odoo-lsp/uses";
}

async fn uses(server: &mut async_lsp::ServerSocket, root: &Path, uri: &Url, position: Position) -> serde_json::Value {
	server
		.request::<UsesRequest>(serde_json::json!({
			"textDocument": {"uri": uri},
			"position": position,
			// a link to the `client` of the fixture
			"first": [Url::from_file_path(root.join("linked")).unwrap()],
		}))
		.await
		.expect("uses failed")
		.expect("nothing at this position")
}

/// The lines (counted from 1) listed under `key`, those of the client only.
fn lines_of(root: &Path, uses: &serde_json::Value, key: &str) -> Vec<String> {
	let locations: Vec<Location> = serde_json::from_value(uses[key].clone()).unwrap();
	let mut lines = (locations.iter())
		.filter_map(|location| {
			let path = location.uri.to_file_path().unwrap();
			let path = path.strip_prefix(root).unwrap().to_string_lossy().into_owned();
			(path.starts_with("client/")).then(|| format!("{path}:{}", location.range.start.line + 1))
		})
		.collect::<Vec<_>>();
	lines.sort();
	lines
}

/// Where `needle` is first found in `path`.
fn position_of(path: &Path, needle: &str) -> Position {
	let text = std::fs::read_to_string(path).unwrap();
	let (line, column) = (text.lines().enumerate())
		.find_map(|(line, text)| Some((line, text.find(needle)?)))
		.unwrap_or_else(|| panic!("no {needle} in {}", path.display()));
	Position {
		line: line as u32,
		character: column as u32,
	}
}

/// The lines of `fixtures/uses/client` that say at their end to be a `use` of the field, a
/// `possible` one, or one `elsewhere`, after `prefix`. Those that say nothing are not to be listed.
fn marked(root: &Path, prefix: &str) -> HashMap<&'static str, Vec<String>> {
	let mut marked = HashMap::from([("use", vec![]), ("possible", vec![]), ("elsewhere", vec![])]);
	let mut folders = vec![root.join("client")];
	while let Some(folder) = folders.pop() {
		for entry in std::fs::read_dir(folder).unwrap() {
			let path = entry.unwrap().path();
			// `linked` leads out of `client`, `again` back into it
			if path.file_name().is_some_and(|name| name == "again") {
				continue;
			}
			if path.is_dir() {
				folders.push(path);
				continue;
			}
			let name = path.strip_prefix(root).unwrap().display().to_string();
			for (line, text) in std::fs::read_to_string(&path).unwrap().lines().enumerate() {
				let Some((_, marks)) = (text.rsplit_once(" # "))
					.or_else(|| text.rsplit_once(" -- "))
					.or_else(|| text.rsplit_once("<!-- "))
					.or_else(|| text.rsplit_once(" // "))
				else {
					continue;
				};
				for mark in marks.trim_end_matches("-->").split_whitespace() {
					if let Some(lines) = mark.strip_prefix(prefix).and_then(|mark| marked.get_mut(mark)) {
						lines.push(format!("{name}:{}", line + 1));
					}
				}
			}
		}
	}
	marked
}

fn assert_as_marked(root: &Path, answer: &serde_json::Value, mut expected: HashMap<&str, Vec<String>>) {
	expected.values_mut().for_each(|lines| lines.sort());
	for key in ["use", "possible"] {
		let mut lines = lines_of(root, answer, if key == "use" { "uses" } else { key });
		lines.dedup();
		assert_eq!(lines, expected[key], "{key}");
	}
	let elsewhere: HashMap<String, usize> = serde_json::from_value(answer["elsewhere"].clone()).unwrap();
	assert_eq!(
		elsewhere.values().sum::<usize>(),
		expected["elsewhere"].len(),
		"{elsewhere:?}"
	);
	assert_eq!(answer["unread"], 0);
	assert_eq!(answer["unread_elsewhere"], 0);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
#[timeout(Duration::from_secs(20))]
async fn uses_tell_every_place_apart() {
	let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/uses");
	let mut server = start_server(&root).await;
	let parcel = root.join("client/app/models/parcel.py");
	let uri = open(&mut server, &parcel);

	let mut expected = marked(&root, "");
	(expected.get_mut("use").unwrap()).push("client/app/data/x.parcel.csv:1".to_string());
	let gross_kg = position_of(&parcel, "gross_kg");
	let answer = uses(&mut server, &root, &uri, gross_kg).await;
	assert_eq!(answer["kind"], "property");
	assert_eq!(answer["model"], "x.parcel");
	assert_eq!(
		lines_of(&root, &answer, "definitions"),
		["client/app/models/parcel.py:7"]
	);
	assert_as_marked(&root, &answer, expected);
	// a module that does not depend on this one has a field of that name too
	assert_eq!(answer["unrelated"], 2);

	// the same answer from a view, where the field is in an expression
	let views = root.join("client/app/views/parcel_views.xml");
	let views_uri = open(&mut server, &views);
	let mut in_view = position_of(&views, "not gross_kg");
	in_view.character += 5;
	assert_eq!(uses(&mut server, &root, &views_uri, in_view).await, answer);
	assert_eq!(
		definition(&mut server, &root, &views_uri, in_view.line, in_view.character)
			.await
			.as_deref(),
		Some("client/app/models/parcel.py:6:4")
	);

	// what every model has is only followed on this one
	let mut write = position_of(&parcel, "def write");
	write.character += 5;
	let answer = uses(&mut server, &root, &uri, write).await;
	assert_eq!(lines_of(&root, &answer, "uses"), ["client/app/models/parcel.py:19"]);
	assert_eq!(answer["elsewhere"], serde_json::json!({"x.pallet": 1}));
	assert_eq!(answer["words"], 0);
	assert_eq!(answer["uses"].as_array().unwrap().len(), 3, "{}", answer["uses"]);

	// a model is used by its name, not where that begins the name of another, also where the
	// module does not depend on its own
	let answer = uses(&mut server, &root, &uri, position_of(&parcel, "x.parcel")).await;
	assert_eq!(answer["kind"], "model");
	let turns = "client/app/models/turns.py";
	let mut named = (std::fs::read_to_string(root.join(turns)).unwrap().lines().enumerate())
		.filter(|(_, line)| line.contains(r#""x.parcel""#))
		.map(|(line, _)| format!("{turns}:{}", line + 1))
		.collect::<Vec<_>>();
	named.extend(
		[
			"client/app/controllers/api.py:10",
			"client/app/lib/api.py:2",
			"client/app/models/carrier.py:21",
			"client/app/models/carrier.py:23",
			"client/app/models/carrier.py:5",
			"client/app/models/names.py:22",
			"client/app/models/names.py:33",
			"client/app/models/names.py:36",
			"client/app/models/names.py:50",
			"client/app/models/names.py:6",
			"client/app/models/names.py:61",
			"client/app/models/parcel.py:5",
			"client/app/tests/common.py:14",
			"client/app/tests/common.py:8",
			"client/app/views/carrier_views.xml:3",
			"client/app/views/carrier_views.xml:56",
			"client/app/views/parcel_views.xml:29",
			"client/app/views/parcel_views.xml:3",
			"client/far/soft.py:2",
			"client/far/soft.py:3",
			"client/later/__init__.py:5",
			"client/linked/__init__.py:5",
		]
		.map(String::from),
	);
	named.sort();
	assert_eq!(lines_of(&root, &answer, "uses"), named);
	// its table
	let mut tables = marked(&root, "table:").remove("possible").unwrap();
	tables.extend(
		[
			"client/app/migrations/17.0.1.0/post.py:2",
			"client/app/models/carrier.py:11",
			"client/app/models/carrier.py:12",
			"client/app/models/parcel.py:23",
			"client/far/soft.py:7",
		]
		.map(String::from),
	);
	tables.sort();
	assert_eq!(lines_of(&root, &answer, "possible"), tables);
	// _("Moved the table x_parcel")
	assert_eq!(answer["words"], 1);

	_ = server.shutdown(()).await;
	_ = server.exit(());
}

/// A name of one word is also one of texts, and a field that a model has through `_inherits` is
/// hidden by one of its own.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
#[timeout(Duration::from_secs(20))]
async fn uses_of_a_name_that_is_a_word() {
	let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/uses");
	let mut server = start_server(&root).await;
	let parcel = root.join("core/parcel/models.py");
	let uri = open(&mut server, &parcel);

	let mut expected = marked(&root, "carrier:");
	(expected.get_mut("possible").unwrap()).extend([
		"client/app/data/dashboard.json:1".to_string(),
		"client/app/data/ir.exports.line.csv:2".to_string(),
	]);
	// the column of the model that has its own
	(expected.get_mut("elsewhere").unwrap()).push("client/app/data/x.insured.csv:1".to_string());
	let answer = uses(&mut server, &root, &uri, position_of(&parcel, "carrier")).await;
	assert_as_marked(&root, &answer, expected);
	// "the carrier of a parcel", _("ask the carrier"), <p>Ask the carrier first</p>, the string and
	// help of a field and the row of an export
	assert_eq!(answer["words"], 6);

	// a button in the lines of a parcel calls a method of the lines
	let mut cancel = position_of(&parcel, "def cancel");
	cancel.character += 5;
	let answer = uses(&mut server, &root, &uri, cancel).await;
	assert_eq!(answer["model"], "x.parcel.line");
	assert_eq!(
		lines_of(&root, &answer, "uses"),
		[
			"client/app/models/carrier.py:16",
			"client/app/views/carrier_views.xml:12"
		]
	);

	_ = server.shutdown(()).await;
	_ = server.exit(());
}

/// An agent changes many files and asks once: the answer is on what they say now, also of a file
/// that was not open, whose definitions have moved since it was indexed.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
#[timeout(Duration::from_secs(20))]
async fn uses_are_of_the_files_as_they_are_now() {
	const FILES: usize = 40;
	let root = std::env::temp_dir().join(format!("odoo-lsp-test-uses-{}", std::process::id()));
	_ = std::fs::remove_dir_all(&root);
	std::fs::create_dir_all(root.join("client/foo")).unwrap();
	std::fs::write(root.join("client/foo/__manifest__.py"), r#"{"name": "foo"}"#).unwrap();
	let model = root.join("client/foo/model.py");
	let text = "class Foo(Model):\n    _name = \"foo\"\n\n    weight = fields.Float()\n\n    def close(self):\n        return True\n";
	std::fs::write(&model, text).unwrap();
	let file = |n: usize| root.join(format!("client/foo/more_{n}.py"));
	let more = |n: usize, body: &str| {
		format!("class Foo{n}(Model):\n    _inherit = \"foo\"\n\n    def more_{n}(self):\n{body}")
	};
	for n in 0..FILES {
		std::fs::write(file(n), more(n, "        return 1\n")).unwrap();
	}

	let mut server = start_server(&root).await;
	let uri = open(&mut server, &model);
	for n in 0..FILES {
		open(&mut server, &file(n));
	}
	for round in 0..5 {
		let body = "        x = 1\n".repeat(200 + round) + "        return self.weight\n";
		for n in 0..FILES {
			_ = server.did_change(DidChangeTextDocumentParams {
				text_document: VersionedTextDocumentIdentifier {
					uri: Url::from_file_path(file(n)).unwrap(),
					version: round as i32 + 2,
				},
				content_changes: vec![TextDocumentContentChangeEvent {
					range: None,
					range_length: None,
					text: more(n, &body),
				}],
			});
		}
		let answer = uses(&mut server, &root, &uri, position_of(&model, "weight")).await;
		let lines = lines_of(&root, &answer, "uses");
		assert_eq!(lines.len(), FILES, "round {round}: {lines:?}");
		assert!(
			lines.iter().all(|line| line.ends_with(&format!(":{}", 205 + round))),
			"{lines:?}"
		);
	}

	// not said to the server, whose index has `close` where it is called now
	let moved = text.replace(
		"    def close",
		"    def finish(self):\n        return self.close()\n\n    def close",
	);
	_ = server.did_close(DidCloseTextDocumentParams {
		text_document: TextDocumentIdentifier { uri },
	});
	std::fs::write(
		&model,
		moved.replace("def finish(self):\n        return", "def finish(self): return"),
	)
	.unwrap();
	let asking = root.join("client/foo/asking.py");
	std::fs::write(
		&asking,
		"class Asking(Model):\n    _inherit = \"foo\"\n\n    def ask(self):\n        self.close()\n",
	)
	.unwrap();
	let uri = open(&mut server, &asking);
	let answer = uses(&mut server, &root, &uri, position_of(&asking, "close")).await;
	assert_eq!(lines_of(&root, &answer, "definitions"), ["client/foo/model.py:8"]);
	assert_eq!(
		lines_of(&root, &answer, "uses"),
		["client/foo/asking.py:5", "client/foo/model.py:6"]
	);

	// nor that the file is gone
	std::fs::remove_file(&model).unwrap();
	let answer = uses(&mut server, &root, &uri, position_of(&asking, "close")).await;
	assert_eq!(lines_of(&root, &answer, "definitions"), Vec::<String>::new());

	_ = server.shutdown(()).await;
	_ = server.exit(());
	_ = std::fs::remove_dir_all(&root);
}

/// Without any time, nothing is read, and that is said.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
#[timeout(Duration::from_secs(20))]
async fn uses_say_what_was_not_read() {
	let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/uses");
	let mut server = start_server(&root).await;
	let parcel = root.join("client/app/models/parcel.py");
	let uri = open(&mut server, &parcel);
	let answer = (server.request::<UsesRequest>(serde_json::json!({
		"textDocument": {"uri": uri},
		"position": position_of(&parcel, "gross_kg"),
		"first": [Url::from_file_path(root.join("client")).unwrap()],
		"budget": 0,
	})))
	.await
	.expect("uses failed")
	.expect("no symbol");
	assert_eq!(answer["uses"], serde_json::json!([]));
	assert!(answer["unread"].as_u64().unwrap() > 20, "{}", answer["unread"]);

	_ = server.shutdown(()).await;
	_ = server.exit(());
}

/// What a file under review holds must not take the server down.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
#[timeout(Duration::from_secs(20))]
async fn uses_survive_an_endless_chain() {
	let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/uses");
	let mut server = start_server(&root).await;
	let parcel = root.join("client/app/models/parcel.py");
	let uri = open(&mut server, &parcel);

	let mut text =
		"class TestChain(TransactionCase):\n    def setUp(self):\n        self.a0 = self.env['x.parcel']\n".to_string();
	for n in 1..5000 {
		text += &format!("        self.a{n} = self.a{}\n", n - 1);
	}
	text += "        self.a20.gross_kg\n        self.a4999.gross_kg\n";
	_ = server.did_open(DidOpenTextDocumentParams {
		text_document: TextDocumentItem {
			uri: Url::from_file_path(root.join("client/app/tests/test_parcel.py")).unwrap(),
			language_id: "python".to_string(),
			version: 1,
			text,
		},
	});
	let answer = uses(&mut server, &root, &uri, position_of(&parcel, "gross_kg")).await;
	assert_eq!(answer["unread"], 0);
	let chain = "client/app/tests/test_parcel.py:5003".to_string();
	assert!(lines_of(&root, &answer, "uses").contains(&chain));
	let chain = "client/app/tests/test_parcel.py:5004".to_string();
	assert!(lines_of(&root, &answer, "possible").contains(&chain));

	_ = server.shutdown(()).await;
	_ = server.exit(());
}

/// `path:line:character` of `location`, relative to `root`.
fn location_at(root: &Path, location: &Location) -> String {
	let path = location.uri.to_file_path().unwrap();
	let path = path.strip_prefix(root).unwrap().to_string_lossy().into_owned();
	format!(
		"{path}:{}:{}",
		location.range.start.line, location.range.start.character
	)
}

fn text_document_position(uri: &Url, line: u32, character: u32) -> TextDocumentPositionParams {
	TextDocumentPositionParams {
		text_document: TextDocumentIdentifier { uri: uri.clone() },
		position: Position { line, character },
	}
}

/// Where go-to-definition at `line`, `character` of `uri` leads.
async fn definition(
	server: &mut async_lsp::ServerSocket,
	root: &Path,
	uri: &Url,
	line: u32,
	character: u32,
) -> Option<String> {
	let definition = server
		.definition(GotoDefinitionParams {
			text_document_position_params: text_document_position(uri, line, character),
			work_done_progress_params: Default::default(),
			partial_result_params: Default::default(),
		})
		.await
		.expect("definition failed");
	match definition? {
		GotoDefinitionResponse::Scalar(location) => Some(location_at(root, &location)),
		other => panic!("unexpected definition {other:?}"),
	}
}

/// `caller path:line:character [ranges]` of each caller of the method at `line`, `character`.
async fn incoming_calls(
	server: &mut async_lsp::ServerSocket,
	root: &Path,
	uri: &Url,
	line: u32,
	character: u32,
) -> Vec<String> {
	let items = server
		.prepare_call_hierarchy(CallHierarchyPrepareParams {
			text_document_position_params: text_document_position(uri, line, character),
			work_done_progress_params: Default::default(),
		})
		.await
		.expect("prepareCallHierarchy failed");
	let item = items
		.and_then(|items| items.into_iter().next())
		.expect("no call hierarchy item");
	let calls = server
		.incoming_calls(CallHierarchyIncomingCallsParams {
			item,
			work_done_progress_params: Default::default(),
			partial_result_params: Default::default(),
		})
		.await
		.expect("incomingCalls failed")
		.unwrap_or_default();
	let mut calls = (calls.into_iter())
		.map(|call| {
			let from = Location {
				uri: call.from.uri.clone(),
				range: call.from.selection_range,
			};
			let ranges = (call.from_ranges.iter())
				.map(|range| format!("{}:{}", range.start.line, range.start.character))
				.collect::<Vec<_>>();
			format!(
				"{} {} [{}]",
				call.from.name,
				location_at(root, &from),
				ranges.join(", ")
			)
		})
		.collect::<Vec<_>>();
	calls.sort();
	calls
}

/// `path:start-end new_text` of each edit renaming the symbol at `line`, `character` of `uri`.
async fn rename(
	server: &mut async_lsp::ServerSocket,
	root: &Path,
	uri: &Url,
	line: u32,
	character: u32,
	new_name: &str,
) -> Vec<String> {
	let edit = server
		.rename(RenameParams {
			text_document_position: text_document_position(uri, line, character),
			new_name: new_name.to_string(),
			work_done_progress_params: Default::default(),
		})
		.await
		.expect("rename failed")
		.expect("nothing to rename");
	let mut edits = vec![];
	for (uri, changes) in edit.changes.unwrap_or_default() {
		for change in changes {
			let start = location_at(
				root,
				&Location {
					uri: uri.clone(),
					range: change.range,
				},
			);
			let end = change.range.end;
			edits.push(format!("{start}-{}:{} {}", end.line, end.character, change.new_text));
		}
	}
	edits.sort();
	edits
}

/// `path:line:character` of each reference at `line`, `character` of `uri`, relative to `root`
/// and sorted.
async fn references(
	server: &mut async_lsp::ServerSocket,
	root: &Path,
	uri: &Url,
	line: u32,
	character: u32,
) -> Vec<String> {
	let locations = server
		.references(ReferenceParams {
			text_document_position: TextDocumentPositionParams {
				text_document: TextDocumentIdentifier { uri: uri.clone() },
				position: Position { line, character },
			},
			work_done_progress_params: Default::default(),
			partial_result_params: Default::default(),
			context: ReferenceContext {
				include_declaration: true,
			},
		})
		.await
		.expect("references failed")
		.unwrap_or_default();
	let mut locations = (locations.into_iter())
		.map(|location| {
			let path = location.uri.to_file_path().unwrap();
			let path = path.strip_prefix(root).unwrap().to_string_lossy().into_owned();
			format!(
				"{path}:{}:{}",
				location.range.start.line, location.range.start.character
			)
		})
		.collect::<Vec<_>>();
	locations.sort();
	locations
}

/// A branch switch or a pull changes files the editor never told the server about. With file
/// watching, the client reports them and the index has to catch up without a restart.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
#[timeout(Duration::from_secs(20))]
async fn notices_changes_on_disk() {
	let root = std::env::temp_dir().join(format!("odoo-lsp-test-watch-{}", std::process::id()));
	_ = std::fs::remove_dir_all(&root);
	std::fs::create_dir_all(root.join("foo")).unwrap();
	std::fs::write(root.join("foo/__manifest__.py"), r#"{"name": "foo"}"#).unwrap();
	let models = root.join("foo/models.py");
	std::fs::write(
		&models,
		"class Foo(Model):\n    _name = \"foo\"\n\n    before = fields.Char()\n\n    def method(self):\n        self.\n",
	)
	.unwrap();
	let extension = root.join("foo/extension.py");
	std::fs::write(&extension, "class FooExtension(Model):\n    _inherit = \"foo\"\n").unwrap();

	let mut server = start_server(&root).await;
	let uri = open(&mut server, &models);
	let labels = complete_on_self(&mut server, &uri, &models).await;
	assert!(labels.contains(&"before".to_string()), "{labels:?}");
	assert!(!labels.contains(&"after".to_string()), "{labels:?}");

	// what `git checkout` does: rewrite a file that is not open, behind the server's back
	std::fs::write(
		&extension,
		"class FooExtension(Model):\n    _inherit = \"foo\"\n\n    after = fields.Char()\n",
	)
	.unwrap();
	_ = server.did_change_watched_files(DidChangeWatchedFilesParams {
		changes: vec![FileEvent {
			uri: Url::from_file_path(&extension).unwrap(),
			typ: FileChangeType::CHANGED,
		}],
	});
	// the rebuild is debounced
	tokio::time::sleep(Duration::from_millis(800)).await;

	let labels = complete_on_self(&mut server, &uri, &models).await;
	assert!(labels.contains(&"after".to_string()), "{labels:?}");
	assert!(labels.contains(&"before".to_string()), "{labels:?}");

	_ = server.shutdown(()).await;
	_ = server.exit(());
	_ = std::fs::remove_dir_all(&root);
}

/// Full-server harness for the "deadlock when opening files" symptom.
///
/// Mimics an editor opening every source file in a project at once on a low-core
/// machine (`worker_threads = 1`, high `concurrency_level`) and immediately asking
/// each for diagnostics. If any shared lock (a `DashMap` shard guard or a `by_prefix`
/// `RwLock`) is held across an `.await` — or across the blocking module-load globwalk
/// — a worker thread wedges and the diagnostic requests never return. That is caught
/// by the per-probe `tokio::time::timeout` (a true worker-block can't be rescued by
/// the server's own `TimeoutLayer`, since a blocked thread can't poll it).
#[rstest]
#[case("basic")]
#[case("basic_xml")]
#[case("auto_install_basic")]
#[case("super_analysis")]
#[case("python_imports")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[timeout(Duration::from_secs(120))]
async fn concurrent_open_stays_responsive(#[case] fixture: &str) {
	init_tracing();
	let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(fixture);
	// High concurrency + a single worker thread is the worst case that matches the
	// user's report (deadlocks more often on weaker machines / lower core counts).
	let mut server = server::setup_lsp_server(Some(16));

	server
		.initialize(InitializeParams {
			workspace_folders: Some(vec![WorkspaceFolder {
				uri: Url::from_file_path(&root).unwrap(),
				name: fixture.to_string(),
			}]),
			..Default::default()
		})
		.await
		.expect("initialize failed");
	_ = server.notify::<notification::Initialized>(InitializedParams {});

	let pattern = root.join("**/*.{py,xml,js}");
	let files: Vec<PathBuf> = globwalk::glob(pattern.to_string_lossy())
		.unwrap()
		.filter_map(|entry| entry.ok().map(|entry| entry.into_path()))
		.collect();
	assert!(!files.is_empty(), "fixture {fixture} has no source files");

	// Open every file at once and demand diagnostics for each, all concurrently.
	let mut probes: FuturesUnordered<_> = files
		.iter()
		.cloned()
		.map(|path| {
			let mut server = server.clone();
			async move {
				let text = std::fs::read_to_string(&path).unwrap_or_default();
				let uri = Url::from_file_path(&path).unwrap();
				let language_id = match path.extension().and_then(|ext| ext.to_str()) {
					Some("xml") => "xml",
					Some("js") => "javascript",
					_ => "python",
				}
				.to_string();
				_ = server.did_open(DidOpenTextDocumentParams {
					text_document: TextDocumentItem {
						uri: uri.clone(),
						language_id,
						version: 1,
						text,
					},
				});
				server
					.document_diagnostic(DocumentDiagnosticParams {
						text_document: TextDocumentIdentifier { uri },
						identifier: None,
						previous_result_id: None,
						work_done_progress_params: Default::default(),
						partial_result_params: Default::default(),
					})
					.await
			}
		})
		.collect();

	let mut completed = 0usize;
	loop {
		match tokio::time::timeout(Duration::from_secs(30), probes.next()).await {
			Ok(Some(res)) => {
				res.unwrap_or_else(|err| panic!("diagnostic request errored: {err:?}"));
				completed += 1;
			}
			Ok(None) => break,
			Err(_) => panic!(
				"server became unresponsive after {completed}/{} files — deadlock while opening files",
				files.len()
			),
		}
	}
	assert_eq!(completed, files.len());

	_ = server.shutdown(()).await;
	_ = server.exit(());
}

/// Opens `path` and waits until the server has finished processing the `did_open`.
async fn open_document(mut server: async_lsp::ServerSocket, path: PathBuf) {
	let text = match std::fs::read_to_string(&path) {
		Ok(t) => t,
		Err(e) => panic!("Failed to read {}: {e}", path.display()),
	};

	let language_id = match path.extension().unwrap().to_string_lossy().as_ref() {
		"py" => "python",
		"xml" => "xml",
		"js" => "javascript",
		unk => panic!("unknown file extension {unk}"),
	}
	.to_string();

	let uri = Url::from_file_path(&path).unwrap();

	_ = server.did_open(DidOpenTextDocumentParams {
		text_document: TextDocumentItem {
			uri: uri.clone(),
			language_id,
			version: 1,
			text,
		},
	});

	// any request on the document blocks until its `did_open` is done
	_ = server
		.document_diagnostic(DocumentDiagnosticParams {
			text_document: TextDocumentIdentifier { uri },
			identifier: None,
			previous_result_id: None,
			work_done_progress_params: Default::default(),
			partial_result_params: Default::default(),
		})
		.await;
}

async fn gather_expecteds(mut server: async_lsp::ServerSocket, path: PathBuf, expected: Expected) -> Vec<String> {
	let mut diffs = vec![];

	let uri = Url::from_file_path(&path).unwrap();

	let diags = server
		.document_diagnostic(DocumentDiagnosticParams {
			text_document: TextDocumentIdentifier { uri: uri.clone() },
			identifier: None,
			previous_result_id: None,
			work_done_progress_params: Default::default(),
			partial_result_params: Default::default(),
		})
		.await;
	if let Ok(DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(report))) = diags {
		let actual = report
			.full_document_diagnostic_report
			.items
			.iter()
			.map(|diag| (diag.range.start, diag.message.clone()))
			.collect::<Vec<_>>();
		if expected.diag[..] != actual[..] {
			diffs.push(format!(
				"[diag] {}\n{}",
				path.display(),
				Comparison::new(&expected.diag[..], &actual[..]),
			));
		}

		if !expected.related.is_empty() {
			// Group consecutive ^related assertions by their position
			// They should all point to the same line/character where an assertion exists
			let mut related_groups: Vec<(Position, Vec<String>)> = Vec::new();

			for (pos, msg) in &expected.related {
				if let Some(last_group) = related_groups.last_mut()
					&& last_group.0 == *pos
				{
					last_group.1.push(msg.clone());
					continue;
				}
				// Start a new group
				related_groups.push((*pos, vec![msg.clone()]));
			}

			for (pos, expected_msgs) in related_groups {
				// The position of ^related assertions points to the line above them
				// First check if there's a diagnostic at this position
				let diag_at_pos = report
					.full_document_diagnostic_report
					.items
					.iter()
					.find(|d| d.range.start.line == pos.line && d.range.start.character == pos.character);

				if let Some(diag) = diag_at_pos {
					let actual_related = diag
						.related_information
						.as_ref()
						.map(|r| r.iter().map(|info| info.message.clone()).collect::<Vec<_>>())
						.unwrap_or_default();

					if expected_msgs.len() != actual_related.len() {
						diffs.push(format!(
							"[related] {}:{}:{}\n\nExpected {} related entries but found {}:\n\nExpected:\n{}\n\nActual:\n{}",
							path.display(),
							pos.line + 1,
							pos.character + 1,
							expected_msgs.len(),
							actual_related.len(),
							expected_msgs
								.iter()
								.map(|m| format!("  - {}", m))
								.collect::<Vec<_>>()
								.join("\n"),
							if actual_related.is_empty() {
								"  (no related information)".to_string()
							} else {
								actual_related
									.iter()
									.map(|m| format!("  - {}", m))
									.collect::<Vec<_>>()
									.join("\n")
							}
						));
					} else {
						for expected_msg in &expected_msgs {
							if !actual_related.iter().any(|actual| actual.contains(expected_msg)) {
								diffs.push(format!(
									"[related] {}:{}:{}\n\nRelated entry mismatch:\n\nExpected to find:\n  \"{}\"\n\nBut actual related entries were:\n{}",
									path.display(),
									pos.line + 1,
									pos.character + 1,
									expected_msg,
									actual_related.iter().map(|m| format!("  - {}", m)).collect::<Vec<_>>().join("\n")
								));
							}
						}
					}
				} else {
					diffs.push(format!(
						"[related] {}:{}:{}\n\nNo diagnostic found at this position to attach related information to",
						path.display(),
						pos.line + 1,
						pos.character + 1
					));
				}
			}
		}
	} else {
		diffs.push(format!("[diag] failed to get diag: {diags:?}\n\tat {}", path.display()))
	}

	let completions: FuturesUnordered<_> = expected
		.complete
		.iter()
		.map(|(position, expected)| expected_completions(server.clone(), &path, &uri, position, expected))
		.collect();

	let gotodefs: FuturesUnordered<_> = expected
		.jumpdef
		.iter()
		.map(|position| expected_gotodefs(server.clone(), &path, &uri, position))
		.collect();

	let types: FuturesUnordered<_> = expected
		.r#type
		.iter()
		.map(|(position, expected)| expected_types(&server, &path, &uri, position, expected))
		.collect();

	let definitions: FuturesUnordered<_> = expected
		.def
		.iter()
		.map(|position| expected_definitions(&server, &path, &uri, position))
		.collect();

	// Document symbols test
	if !expected.symbol.is_empty() {
		let symbols_result = server
			.clone()
			.document_symbol(DocumentSymbolParams {
				text_document: TextDocumentIdentifier { uri: uri.clone() },
				work_done_progress_params: Default::default(),
				partial_result_params: Default::default(),
			})
			.await;

		match symbols_result {
			Ok(Some(DocumentSymbolResponse::Nested(symbols))) => {
				let actual_names = collect_symbol_names(&symbols);
				for expected_name in &expected.symbol {
					if !actual_names.iter().any(|n| n.contains(expected_name)) {
						diffs.push(format!(
							"[symbol] in {}\n\nExpected symbol '{}' not found.\nActual symbols: {:?}",
							path.display(),
							expected_name,
							actual_names
						));
					}
				}
			}
			Ok(Some(DocumentSymbolResponse::Flat(symbols))) => {
				let actual_names: Vec<_> = symbols.iter().map(|s| s.name.clone()).collect();
				for expected_name in &expected.symbol {
					if !actual_names.iter().any(|n| n.contains(expected_name)) {
						diffs.push(format!(
							"[symbol] in {}\n\nExpected symbol '{}' not found.\nActual symbols: {:?}",
							path.display(),
							expected_name,
							actual_names
						));
					}
				}
			}
			Ok(None) => {
				diffs.push(format!(
					"[symbol] in {}\n\nNo symbols returned, expected: {:?}",
					path.display(),
					expected.symbol
				));
			}
			Err(e) => {
				diffs.push(format!(
					"[symbol] in {}\n\nFailed to get symbols: {:?}",
					path.display(),
					e
				));
			}
		}
	}

	// Inlay hints test
	let hints: FuturesUnordered<_> = expected
		.hint
		.iter()
		.map(|(position, expected_hint)| {
			let mut server = server.clone();
			let uri = uri.clone();
			let path = path.display();
			let position = *position;
			let expected_hint = expected_hint.clone();
			async move {
				// Request hints for a small range around the position
				let range = async_lsp::lsp_types::Range {
					start: Position {
						line: position.line.saturating_sub(1),
						character: 0,
					},
					end: Position {
						line: position.line + 2,
						character: 0,
					},
				};
				let hints_result = server
					.inlay_hint(InlayHintParams {
						text_document: TextDocumentIdentifier { uri },
						range,
						work_done_progress_params: Default::default(),
					})
					.await;

				match hints_result {
					Ok(Some(hints)) => {
						// Find a hint at or near the expected position
						let matching_hint = hints.iter().find(|hint| {
							hint.position.line == position.line && hint.position.character >= position.character
						});

						if let Some(hint) = matching_hint {
							let label = match &hint.label {
								InlayHintLabel::String(s) => s.clone(),
								InlayHintLabel::LabelParts(parts) => parts.iter().map(|p| p.value.as_str()).collect(),
							};
							// Check if the hint contains the expected text
							if !label.contains(&expected_hint) {
								format!(
									"[hint] in {path}:{}:{}\n\nExpected hint containing '{}', got '{}'",
									position.line + 1,
									position.character + 1,
									expected_hint,
									label
								)
							} else {
								String::new()
							}
						} else {
							format!(
								"[hint] in {path}:{}:{}\n\nNo hint found at position, expected '{}'.\nAvailable hints: {:?}",
								position.line + 1,
								position.character + 1,
								expected_hint,
								hints
									.iter()
									.map(|h| format!("{}:{} - {:?}", h.position.line, h.position.character, h.label))
									.collect::<Vec<_>>()
							)
						}
					}
					Ok(None) => {
						format!(
							"[hint] in {path}:{}:{}\n\nNo hints returned, expected '{}'",
							position.line + 1,
							position.character + 1,
							expected_hint
						)
					}
					Err(e) => {
						format!(
							"[hint] in {path}:{}:{}\n\nFailed to get hints: {:?}",
							position.line + 1,
							position.character + 1,
							e
						)
					}
				}
			}
		})
		.collect();

	// Semantic tokens test
	if !expected.token.is_empty() {
		let _rope = odoo_lsp::prelude::Rope::from_str(&std::fs::read_to_string(&path).unwrap_or_default());
		let tokens_result = server
			.clone()
			.semantic_tokens_full(SemanticTokensParams {
				text_document: TextDocumentIdentifier { uri: uri.clone() },
				work_done_progress_params: Default::default(),
				partial_result_params: Default::default(),
			})
			.await;

		match tokens_result {
			Ok(Some(SemanticTokensResult::Tokens(tokens))) => {
				// Decode delta-encoded tokens to absolute positions
				let decoded = decode_semantic_tokens(&tokens.data);

				for (position, expected_type) in &expected.token {
					let matching_token = decoded.iter().find(|t| {
						t.line == position.line
							&& t.start_char <= position.character
							&& position.character < t.start_char + t.length
					});

					if let Some(token) = matching_token {
						let actual_type = token_type_name(token.token_type);
						if actual_type != expected_type {
							diffs.push(format!(
								"[token] in {}:{}:{}\n\nExpected token type '{}', got '{}'",
								path.display(),
								position.line + 1,
								position.character + 1,
								expected_type,
								actual_type
							));
						}
					} else {
						diffs.push(format!(
							"[token] in {}:{}:{}\n\nNo token found at position, expected '{}'.\nAvailable tokens: {:?}",
							path.display(),
							position.line + 1,
							position.character + 1,
							expected_type,
							decoded
								.iter()
								.map(|t| format!(
									"{}:{}-{} {}",
									t.line,
									t.start_char,
									t.start_char + t.length,
									token_type_name(t.token_type)
								))
								.collect::<Vec<_>>()
						));
					}
				}
			}
			Ok(Some(SemanticTokensResult::Partial(_))) => {
				diffs.push(format!(
					"[token] in {}\n\nGot partial result, expected full tokens",
					path.display()
				));
			}
			Ok(None) => {
				diffs.push(format!(
					"[token] in {}\n\nNo tokens returned, expected: {:?}",
					path.display(),
					expected.token
				));
			}
			Err(e) => {
				diffs.push(format!(
					"[token] in {}\n\nFailed to get tokens: {:?}",
					path.display(),
					e
				));
			}
		}
	}

	let mut items = completions //
		.chain(gotodefs)
		.chain(types)
		.chain(definitions)
		.chain(hints);
	while let Some(diff) = items.next().await {
		diffs.push(diff);
	}

	diffs.retain(|diff| !diff.is_empty());

	diffs
}

async fn expected_definitions(server: &async_lsp::ServerSocket, path: &Path, uri: &Url, position: &Position) -> String {
	let mut server = server.clone();
	let uri = uri.clone();
	let path = path.display();
	let definition = server
		.definition(GotoDefinitionParams {
			text_document_position_params: TextDocumentPositionParams {
				text_document: TextDocumentIdentifier { uri },
				position: *position,
			},
			work_done_progress_params: Default::default(),
			partial_result_params: Default::default(),
		})
		.await;
	match definition {
		Ok(Some(GotoDefinitionResponse::Scalar(location))) => {
			// Check if the definition points to a valid file
			if location.uri.to_file_path().is_ok() {
				String::new()
			} else {
				format!(
					"[def] invalid file path in {path}:{}:{}",
					position.line + 1,
					position.character + 1
				)
			}
		}
		Ok(Some(GotoDefinitionResponse::Array(locations))) => {
			if !locations.is_empty() && locations[0].uri.to_file_path().is_ok() {
				String::new()
			} else {
				format!(
					"[def] no valid definitions in {path}:{}:{}",
					position.line + 1,
					position.character + 1
				)
			}
		}
		Ok(Some(GotoDefinitionResponse::Link(_))) => {
			// For now, just accept any link response as valid
			String::new()
		}
		Ok(None) => {
			format!(
				"[def] no definition found in {path}:{}:{}",
				position.line + 1,
				position.character + 1
			)
		}
		Err(e) => {
			format!(
				"[def] failed to get definition: {e:?}\n\tat {path}:{}:{}",
				position.line + 1,
				position.character + 1
			)
		}
	}
}

async fn expected_gotodefs(mut server: async_lsp::ServerSocket, path: &Path, uri: &Url, position: &Position) -> String {
	let uri = uri.clone();
	let path = path.display();
	let definition = server
		.definition(GotoDefinitionParams {
			text_document_position_params: TextDocumentPositionParams {
				text_document: TextDocumentIdentifier { uri },
				position: *position,
			},
			work_done_progress_params: Default::default(),
			partial_result_params: Default::default(),
		})
		.await;

	if let Err(_) | Ok(None) = definition {
		return format!("[jumpdef] in {path}:{}:{}", position.line + 1, position.character + 1);
	}

	String::new()
}

async fn expected_completions(
	mut server: async_lsp::ServerSocket,
	path: &Path,
	uri: &Url,
	position: &Position,
	expected: &[String],
) -> String {
	let uri = uri.clone();
	let path = path.display();
	let completions = server
		.completion(CompletionParams {
			text_document_position: TextDocumentPositionParams {
				text_document: TextDocumentIdentifier { uri },
				position: *position,
			},
			work_done_progress_params: Default::default(),
			partial_result_params: Default::default(),
			context: None,
		})
		.await;
	if let Ok(Some(CompletionResponse::List(list))) = completions {
		let mut actual = list.items.iter().map(|comp| comp.label.to_string()).collect::<Vec<_>>();
		let mut expected_sorted = expected.to_owned();
		actual.sort();
		expected_sorted.sort();
		if expected_sorted != actual {
			format!(
				"[complete] in {path}:{}:{}\n{}",
				position.line + 1,
				position.character + 1,
				Comparison::new(expected, &actual[..]),
			)
		} else {
			String::new()
		}
	} else {
		format!(
			"[complete] failed to get completions: {completions:?}\n\tat {path}:{}:{}",
			position.line + 1,
			position.character + 1
		)
	}
}

async fn expected_types(
	server: &async_lsp::ServerSocket,
	path: &Path,
	uri: &Url,
	position: &Position,
	expected: &String,
) -> String {
	let uri = uri.clone();
	let path = path.display();
	let r#type = server
		.request::<InspectType>(TextDocumentPositionParams {
			text_document: TextDocumentIdentifier { uri: uri.clone() },
			position: *position,
		})
		.await;
	if let Ok(actual) = r#type {
		let actual = actual.as_deref().unwrap_or("None");
		if expected != actual {
			format!(
				"[type] in {path}:{}:{}  {}",
				position.line + 1,
				position.character + 1,
				StrComparison::new(expected, actual),
			)
		} else {
			String::new()
		}
	} else {
		format!(
			"[type] failed to get type: {type:?}\n\tat {path}:{}:{}",
			position.line + 1,
			position.character + 1
		)
	}
}

query! {
	PyExpected();

	((comment) @diag
	(#match? @diag "\\^diag "))

	((comment) @complete
	(#match? @complete "\\^complete "))

	((comment) @type
	(#match? @type "\\^type "))

	((comment) @def
	(#match? @def "\\^def"))

	((comment) @related
	(#match? @related "\\^related "))

	((comment) @symbol
	(#match? @symbol "\\^symbol "))

	((comment) @hint
	(#match? @hint "\\^hint "))

	((comment) @token
	(#match? @token "\\^token "))
}

fn xml_query() -> &'static Query {
	static QUERY: OnceLock<Query> = OnceLock::new();
	const XML_QUERY: &str = r#"
		((Comment) @diag
		(#match? @diag "\\^diag "))

		((Comment) @complete
		(#match? @complete "\\^complete "))

		((Comment) @hint
		(#match? @hint "\\^hint "))

		((Comment) @symbol
		(#match? @symbol "\\^symbol "))

		((Comment) @type
		(#match? @type "\\^type "))

		((Comment) @def
		(#match? @def "\\^def"))
	"#;
	QUERY.get_or_init(|| Query::new(&tree_sitter_xml::LANGUAGE_XML.into(), XML_QUERY).unwrap())
}

fn js_query() -> &'static Query {
	static QUERY: OnceLock<Query> = OnceLock::new();
	const JS_QUERY: &str = r#"
		((comment) @diag
		(#match? @diag "\\^diag "))

		((comment) @complete
		(#match? @complete "\\^complete "))

		((comment) @def
		(#match? @def "\\^def"))
	"#;
	QUERY.get_or_init(|| Query::new(&tree_sitter_javascript::LANGUAGE.into(), JS_QUERY).unwrap())
}

#[derive(Default)]
struct Expected {
	diag: Vec<(Position, String)>,
	complete: Vec<(Position, Vec<String>)>,
	/// Shared with `.complete`, but only when the cursor is pointed at an identifier
	jumpdef: Vec<Position>,
	r#type: Vec<(Position, String)>,
	def: Vec<Position>,
	related: Vec<(Position, String)>,
	symbol: Vec<String>,
	hint: Vec<(Position, String)>,
	token: Vec<(Position, String)>,
}

enum TestLanguages {
	Python,
	Xml,
	JavaScript,
}

impl TestLanguages {
	/// Returns the comment prefix for this language
	fn comment_prefix(&self) -> &'static str {
		match self {
			TestLanguages::Xml => "<!--",
			TestLanguages::JavaScript => "//",
			TestLanguages::Python => "#",
		}
	}

	/// Returns the comment suffix for this language (if any)
	fn comment_suffix(&self) -> Option<&'static str> {
		match self {
			TestLanguages::Xml => Some("-->"),
			_ => None,
		}
	}

	/// Extracts the content from a comment node
	fn extract_comment_content<'a>(&self, node_text: &'a str) -> &'a str {
		let text = node_text.strip_prefix(self.comment_prefix()).unwrap_or(node_text);
		if let Some(suffix) = self.comment_suffix() {
			text.strip_suffix(suffix).unwrap_or(text).trim()
		} else {
			text.trim()
		}
	}
}

enum InspectType {}
impl request::Request for InspectType {
	const METHOD: &'static str = "odoo-lsp/inspect-type";
	type Params = TextDocumentPositionParams;
	type Result = Option<String>;
}

/// Represents a parsed assertion from test files
#[derive(Debug, Clone)]
struct ParsedAssertion {
	line: u32,
	character: u32,
	kind: String,
	value: String,
	is_alphanumeric: bool,
}

impl ParsedAssertion {
	/// Creates a Position pointing to the line above this assertion
	fn target_position(&self) -> Position {
		Position {
			line: self.line.saturating_sub(1),
			character: self.character,
		}
	}

	/// Checks if this assertion is on the line immediately after another
	fn is_consecutive_to(&self, other: &ParsedAssertion) -> bool {
		self.line == other.line + 1
	}
}

fn gather_assertions(root: &Path, lang: TestLanguages) -> HashMap<PathBuf, Expected> {
	let (glob, query, language) = match lang {
		TestLanguages::Python => ("**/*.py", PyExpected::query as fn() -> _, tree_sitter_python::LANGUAGE),
		TestLanguages::Xml => ("**/*.xml", xml_query as _, tree_sitter_xml::LANGUAGE_XML),
		TestLanguages::JavaScript => ("**/*.js", js_query as _, tree_sitter_javascript::LANGUAGE),
	};

	let path = root.join(glob).to_string_lossy().into_owned();
	let mut expected = HashMap::<_, Expected>::new();

	for file in globwalk::glob(&path).unwrap() {
		let Ok(file) = file else { continue };
		let contents = std::fs::read_to_string(file.path()).unwrap();
		let rope = Rope::from_str(&contents);
		let rope = rope.slice(..);
		let expected = expected.entry(file.into_path()).or_default();
		let mut parser = Parser::new();
		parser.set_language(&language.into()).unwrap();
		let ast = parser.parse(contents.as_bytes(), None).unwrap();
		let mut cursor = QueryCursor::new();

		// First pass: collect all assertions
		let mut assertions = Vec::new();
		let mut captures = cursor.captures(query(), ast.root_node(), contents.as_bytes());
		while let Some((match_, _)) = captures.next() {
			for capture in match_.captures {
				if let Some(assertion) = parse_assertion_from_capture(capture, &contents, &lang, rope) {
					assertions.push(assertion);
				}
			}
		}

		// Sort assertions by line number to process them in order
		assertions.sort_by_key(|a| a.line);

		// Second pass: process assertions and handle consecutive related
		process_assertions(expected, assertions);
	}

	expected
}

/// Parse a single assertion from a tree-sitter capture
fn parse_assertion_from_capture(
	capture: &tree_sitter::QueryCapture,
	contents: &str,
	lang: &TestLanguages,
	rope: RopeSlice<'_>,
) -> Option<ParsedAssertion> {
	let node_text = capture.node.utf8_text(contents.as_bytes()).ok()?;

	// Find the caret position in the original node text
	let caret_pos_in_node = node_text.find('^')?;

	// Extract comment content for parsing the assertion
	let comment_content = lang.extract_comment_content(node_text);

	// Parse the assertion - find caret in the comment content
	let caret_pos_in_content = comment_content.find('^')?;
	let assertion_text = &comment_content[caret_pos_in_content..];
	let assertion_content = assertion_text.strip_prefix("^")?.trim();

	let (kind, value) = if let Some((k, v)) = assertion_content.split_once(' ') {
		(k.to_string(), v.to_string())
	} else if assertion_content == "def" {
		("def".to_string(), String::new())
	} else {
		return None; // Skip invalid assertions
	};

	// Calculate position
	let range = capture.node.range();
	let line: u32 = range.start_point.row as _;
	// The character position is where the caret appears in the original line
	let character = (range.start_point.column + caret_pos_in_node) as u32;

	// is the character one line above alphanumeric?
	let ByteOffset(above_caret) = rope_conv(
		tower_lsp_server::ls_types::Position {
			line: line.saturating_sub(1),
			character,
		},
		rope,
	);
	let is_alphanumeric = rope.char(above_caret).is_alphanumeric();

	Some(ParsedAssertion {
		line,
		character,
		kind,
		value,
		is_alphanumeric,
	})
}

/// Process parsed assertions and populate the Expected struct
fn process_assertions(expected: &mut Expected, assertions: Vec<ParsedAssertion>) {
	let mut i = 0;
	let mut last_non_related_position: Option<Position> = None;

	while i < assertions.len() {
		let assertion = &assertions[i];
		let position = assertion.target_position();

		match assertion.kind.as_str() {
			"complete" => {
				let completions = assertion.value.split(' ').map(String::from).collect();
				expected.complete.push((position, completions));
				if assertion.is_alphanumeric {
					expected.jumpdef.push(position);
				}
				last_non_related_position = Some(position);
				i += 1;
			}
			"diag" => {
				expected.diag.push((position, assertion.value.clone()));
				last_non_related_position = Some(position);
				i += 1;
			}
			"type" => {
				expected.r#type.push((position, assertion.value.clone()));
				last_non_related_position = Some(position);
				i += 1;
			}
			"def" => {
				expected.def.push(position);
				last_non_related_position = Some(position);
				i += 1;
			}
			"symbol" => {
				// Symbol assertions are file-level, listing expected symbol names
				expected.symbol.push(assertion.value.clone());
				i += 1;
			}
			"hint" => {
				// Hint assertions check for inlay hint at specific position
				expected.hint.push((position, assertion.value.clone()));
				last_non_related_position = Some(position);
				i += 1;
			}
			"token" => {
				// Token assertions check for semantic token at specific position
				expected.token.push((position, assertion.value.clone()));
				last_non_related_position = Some(position);
				i += 1;
			}
			"related" => {
				// For consecutive related assertions, they should all point to the same position
				// which is the position of the last non-related assertion
				if let Some(target_pos) = last_non_related_position {
					// Collect all consecutive related assertions
					let mut related_group = vec![assertion.value.clone()];
					let mut j = i + 1;

					while j < assertions.len() && assertions[j].kind == "related" {
						if assertions[j].is_consecutive_to(&assertions[j - 1]) {
							related_group.push(assertions[j].value.clone());
							j += 1;
						} else {
							break;
						}
					}

					// Add all related assertions with the same target position
					for msg in related_group {
						expected.related.push((target_pos, msg));
					}

					i = j;
				} else {
					// Standalone related without a preceding assertion
					eprintln!(
						"Warning: ^related assertion at line {} without preceding assertion",
						assertion.line
					);
					expected.related.push((position, assertion.value.clone()));
					i += 1;
				}
			}
			_ => {
				// Unknown assertion type
				eprintln!(
					"Warning: Unknown assertion type '{}' at line {}",
					assertion.kind, assertion.line
				);
				i += 1;
			}
		}
	}
}

/// Recursively collect all symbol names from a nested DocumentSymbol tree
fn collect_symbol_names(symbols: &[DocumentSymbol]) -> Vec<String> {
	let mut names = Vec::new();
	for symbol in symbols {
		names.push(symbol.name.clone());
		if let Some(children) = &symbol.children {
			names.extend(collect_symbol_names(children));
		}
	}
	names
}

/// Decoded semantic token with absolute positions
#[derive(Debug)]
struct DecodedToken {
	line: u32,
	start_char: u32,
	length: u32,
	token_type: u32,
	#[allow(dead_code)]
	modifiers: u32,
}

/// Decode delta-encoded semantic tokens to absolute positions
fn decode_semantic_tokens(tokens: &[SemanticToken]) -> Vec<DecodedToken> {
	let mut decoded = Vec::with_capacity(tokens.len());
	let mut prev_line = 0u32;
	let mut prev_start = 0u32;

	for token in tokens {
		let line = prev_line + token.delta_line;
		let start_char = if token.delta_line == 0 {
			prev_start + token.delta_start
		} else {
			token.delta_start
		};

		decoded.push(DecodedToken {
			line,
			start_char,
			length: token.length,
			token_type: token.token_type,
			modifiers: token.token_modifiers_bitset,
		});

		prev_line = line;
		prev_start = start_char;
	}

	decoded
}

/// Map token type index to name (must match server.rs legend order)
fn token_type_name(index: u32) -> &'static str {
	match index {
		0 => "CLASS",
		1 => "PROPERTY",
		2 => "METHOD",
		3 => "DECORATOR",
		4 => "TYPE",
		5 => "STRING",
		_ => "UNKNOWN",
	}
}

//! Computes `ODOO_LSP_INDEX_SCHEMA`, the fingerprint the persistent index cache is tied to
//! (see `src/index/cache.rs`).
//!
//! Cached blobs carry no schema, so they may only be read by code that produces and lays out
//! indexing results exactly like the code that wrote them. Tying the cache to the whole binary
//! guarantees that, but also throws it away for every unrelated change - completions, hovers,
//! diagnostics - and each time costs every Odoo checkout a full re-index. So the fingerprint
//! covers only the sources that decide *what gets cached*:
//!
//! - the indexers, their tree-sitter queries and the query macro,
//! - the types stored in the cache, and how they are encoded,
//! - the locked dependency versions (grammars, parsers, postcard).
//!
//! If you make indexing depend on a file that is not listed here, list it - or bump `FORMAT` in
//! `src/index/cache.rs`, which is also the way to force a rebuild of everyone's cache.

use std::path::Path;

const INPUTS: &[&str] = &[
	"build.rs",
	"Cargo.lock",
	"crates/ts-macros/src",
	"src/index.rs",
	"src/index",
	"src/component.rs",
	"src/hook.rs",
	"src/model.rs",
	"src/record.rs",
	"src/str.rs",
	"src/template.rs",
	"src/utils.rs",
	"src/utils",
];

fn main() {
	let mut files = vec![];
	for input in INPUTS {
		println!("cargo:rerun-if-changed={input}");
		collect(Path::new(input), &mut files);
	}
	files.sort();

	// FNV-1a: unlike std's hasher it is specified, so the fingerprint does not move with the toolchain.
	let mut hash = 0xcbf29ce484222325u64;
	let mut feed = |bytes: &[u8]| {
		for byte in bytes {
			hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
		}
	};
	for file in files {
		let Ok(contents) = std::fs::read(&file) else { continue };
		feed(file.to_string_lossy().replace('\\', "/").as_bytes());
		// a checkout with CRLF line endings is still the same code
		feed(&contents.into_iter().filter(|byte| *byte != b'\r').collect::<Vec<_>>());
	}
	println!("cargo:rustc-env=ODOO_LSP_INDEX_SCHEMA={hash:016x}");
}

/// Inputs missing from a packaged crate (the workspace members, the lockfile) are simply skipped.
fn collect(path: &Path, files: &mut Vec<std::path::PathBuf>) {
	if path.is_dir() {
		for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
			collect(&entry.path(), files);
		}
	} else if path.is_file() {
		files.push(path.to_owned());
	}
}

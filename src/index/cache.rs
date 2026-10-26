//! Persistent, per-module cache of indexing results.
//!
//! Indexing is parse-bound, not I/O-bound, and every editor/agent session used to redo it from
//! scratch. The result of indexing a module is a plain value though (see `Output` in the parent
//! module), so it is stored on disk and reloaded for as long as the module's files are unchanged.
//!
//! ## Layout
//! `<cache dir>/<namespace>/<hash of module dir>.bin`, where `namespace` identifies the indexing
//! code (see `build.rs`). The encoding carries no schema, so blobs are never shared between
//! builds that index differently.
//!
//! ## Interned symbols
//! [`Spur`]s are only meaningful within one process. While a blob is being encoded or decoded,
//! every symbol goes through a thread-local string table instead: each distinct string is
//! stored once per blob and interned once on load, regardless of how many thousand locations
//! refer to it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lasso::Spur;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use super::{_I, _R};

/// Bump to discard every existing cache, e.g. when indexing starts to depend on a source file that
/// `build.rs` does not fingerprint.
const FORMAT: u32 = 1;

/// Namespaces not used for this long are deleted.
const NAMESPACE_TTL: Duration = Duration::from_secs(14 * 24 * 60 * 60);

// ---------------------------------------------------------------------------------------------
// string table

#[derive(Default)]
struct EncodeTable {
	ids: HashMap<Spur, u32>,
	strings: Vec<&'static str>,
}

thread_local! {
	static ENCODING: RefCell<Option<EncodeTable>> = const { RefCell::new(None) };
	static DECODING: RefCell<Option<Vec<Spur>>> = const { RefCell::new(None) };
}

/// Serializes an interned string as an index into the blob's string table.
pub fn serialize_spur<S: serde::Serializer>(spur: Spur, serializer: S) -> Result<S::Ok, S::Error> {
	let id = ENCODING.with_borrow_mut(|table| {
		let table = table.as_mut()?;
		let next = table.strings.len() as u32;
		Some(*table.ids.entry(spur).or_insert_with(|| {
			table.strings.push(_R(spur));
			next
		}))
	});
	match id {
		Some(id) => serializer.serialize_u32(id),
		None => Err(serde::ser::Error::custom(
			"symbols can only be serialized by index::cache::encode",
		)),
	}
}

/// Inverse of [`serialize_spur`].
pub fn deserialize_spur<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Spur, D::Error> {
	let id = u32::deserialize(deserializer)?;
	DECODING.with_borrow(|table| {
		let table = table
			.as_ref()
			.ok_or_else(|| serde::de::Error::custom("symbols can only be deserialized by index::cache::decode"))?;
		(table.get(id as usize).copied()).ok_or_else(|| serde::de::Error::custom("symbol out of range"))
	})
}

/// Resets the thread-local tables even if (de)serialization panics.
struct ResetTables;
impl Drop for ResetTables {
	fn drop(&mut self) {
		ENCODING.set(None);
		DECODING.set(None);
	}
}

/// Encodes `value`, replacing interned symbols by indices into a string table that precedes it.
pub fn encode<T: Serialize>(value: &T) -> anyhow::Result<Vec<u8>> {
	let _reset = ResetTables;
	ENCODING.set(Some(EncodeTable::default()));
	let payload = postcard::to_stdvec(value)?;
	let table = ENCODING.take().unwrap_or_default();
	let mut blob = postcard::to_stdvec(&table.strings)?;
	blob.extend(payload);
	Ok(blob)
}

/// Inverse of [`encode`]; interns each distinct string exactly once.
pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> anyhow::Result<T> {
	let (strings, payload) = postcard::take_from_bytes::<Vec<&str>>(bytes)?;
	let _reset = ResetTables;
	DECODING.set(Some(strings.into_iter().map(_I).collect()));
	Ok(postcard::from_bytes(payload)?)
}

// ---------------------------------------------------------------------------------------------
// validity

/// Cheap summary of the files a cached module was built from.
///
/// Sizes and modification times are enough to notice edits, additions, deletions and version
/// updates, and cost one `stat` per file.
#[derive(Serialize, Deserialize, PartialEq, Eq, Debug, Clone, Copy, Default)]
pub struct Fingerprint {
	files: u64,
	bytes: u64,
	/// Order-independent mix of every (path, size, mtime).
	mix: u64,
}

impl Fingerprint {
	pub fn add(&mut self, path: &Path, meta: &std::fs::Metadata) {
		let mtime = (meta.modified().ok())
			.and_then(|time| time.duration_since(UNIX_EPOCH).ok())
			.map_or(0, |since| since.as_nanos());
		let mut hasher = std::collections::hash_map::DefaultHasher::new();
		(path, meta.len(), mtime).hash(&mut hasher);
		self.files += 1;
		self.bytes += meta.len();
		self.mix = self.mix.wrapping_add(hasher.finish());
	}
}

// ---------------------------------------------------------------------------------------------
// storage

/// What the `index` section of the project configuration decided, see [`configure`].
struct Settings {
	enabled: bool,
	/// Overrides [`default_root`].
	root: Option<PathBuf>,
	/// `Some(dir())` once it has been worked out for the settings above.
	resolved: Option<Option<PathBuf>>,
}

static SETTINGS: std::sync::RwLock<Settings> = std::sync::RwLock::new(Settings {
	// unit tests index a virtual filesystem, there is nothing to fingerprint
	enabled: !cfg!(test),
	root: None,
	resolved: None,
});

/// Applies `index.cache` and `index.cacheDir` of the project configuration. `None` leaves a
/// setting as it is. The cache is shared by the whole process, so the last workspace to state
/// a preference wins.
pub fn configure(enabled: Option<bool>, root: Option<PathBuf>) {
	let Ok(mut settings) = SETTINGS.write() else { return };
	if let Some(enabled) = enabled {
		settings.enabled = enabled;
	}
	if let Some(root) = root {
		settings.root = Some(root);
	}
	settings.resolved = None;
}

fn default_root() -> Option<PathBuf> {
	if let Some(dir) = std::env::var_os("XDG_CACHE_HOME").filter(|dir| !dir.is_empty()) {
		return Some(PathBuf::from(dir).join("odoo-lsp"));
	}
	#[cfg(windows)]
	let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
	#[cfg(not(windows))]
	let base = std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache"));
	Some(base?.join("odoo-lsp"))
}

/// Blobs carry no schema, so they must only ever be read by code that indexes and lays out its
/// results exactly like the code that wrote them. `ODOO_LSP_INDEX_SCHEMA` is a fingerprint of
/// just those sources, computed by `build.rs`: changing anything else - completions, hovers,
/// diagnostics - or merely rebuilding or reinstalling keeps everyone's cache.
fn namespace() -> String {
	format!("v{FORMAT}-{}", env!("ODOO_LSP_INDEX_SCHEMA"))
}

/// The directory holding this build's blobs, or `None` when caching is disabled or impossible.
pub fn dir() -> Option<PathBuf> {
	if let Some(resolved) = SETTINGS.read().ok()?.resolved.as_ref() {
		return resolved.clone();
	}
	let mut settings = SETTINGS.write().ok()?;
	let resolved = (|| {
		if !settings.enabled {
			return None;
		}
		let root = settings.root.clone().or_else(default_root)?;
		let dir = root.join(namespace());
		if let Err(err) = std::fs::create_dir_all(&dir) {
			warn!("index cache disabled, cannot create {}: {err}", dir.display());
			return None;
		}
		// mark as in use, then drop namespaces of builds that are long gone
		_ = std::fs::File::create(dir.join(".used"));
		prune(&root, &dir);
		debug!("index cache at {}", dir.display());
		Some(dir)
	})();
	settings.resolved = Some(resolved.clone());
	resolved
}

fn prune(root: &Path, current: &Path) {
	let Ok(entries) = std::fs::read_dir(root) else { return };
	for entry in entries.flatten() {
		let path = entry.path();
		if path == current || !path.is_dir() {
			continue;
		}
		let last_used = (std::fs::metadata(path.join(".used")).and_then(|meta| meta.modified()))
			.or_else(|_| entry.metadata().and_then(|meta| meta.modified()));
		let expired = last_used.is_ok_and(|time| {
			SystemTime::now()
				.duration_since(time)
				.is_ok_and(|age| age > NAMESPACE_TTL)
		});
		if expired {
			debug!("pruning stale index cache {}", path.display());
			_ = std::fs::remove_dir_all(&path);
		}
	}
}

/// Deletes every cached blob of every build below `root`.
pub fn clear(root: &Path) -> std::io::Result<()> {
	match std::fs::remove_dir_all(root) {
		Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
		_ => Ok(()),
	}
}

/// Where the cache lives unless `index.cacheDir` says otherwise, whether or not it exists yet.
pub fn default_location() -> Option<PathBuf> {
	default_root()
}

// ---------------------------------------------------------------------------------------------
// cross-process coordination

/// Lock files are shared between keys ("striped"): it bounds the directory to a fixed number
/// of empty files instead of one per blob, while keeping accidental contention between the
/// couple dozen indexing threads of a process negligible.
const LOCK_STRIPES: u64 = 1024;

/// An exclusive advisory lock, released on drop - or by the OS if the process dies, so a
/// crashed or killed server can never leave a stale lock behind.
pub struct Lock(std::fs::File);

impl Drop for Lock {
	fn drop(&mut self) {
		_ = fs4::FileExt::unlock(&self.0);
	}
}

/// Waits for the exclusive right to produce the cache entry of `key`.
///
/// Several servers routinely start cold at the same moment (an editor plus a couple of agents,
/// or several projects on the same Odoo version) and would otherwise all parse the same files.
/// Whoever gets the lock does the work; the others find the finished entry once they are let in.
///
/// Best effort: `None` means "could not lock" (cache disabled, read-only directory, a file
/// system without lock support, a holder stuck for [`ENTRY_PATIENCE`]), in which case callers
/// simply proceed as if uncontended.
pub fn lock(key: &str) -> Option<Lock> {
	lock_in(&dir()?, key, LockKind::Entry)
}

/// Claims a long-running job (pre-warming a whole root) without waiting: `None` also means
/// that someone else holds it right now.
///
/// Such locks get a file of their own. They are held for as long as the job lasts, and on a
/// striped file they would stall every module that happens to share the stripe - including the
/// holder's own modules, since a second handle conflicts even within one process.
pub fn try_lock_job(key: &str) -> Option<Lock> {
	lock_in(&dir()?, key, LockKind::Job)
}

#[derive(Clone, Copy)]
enum LockKind {
	/// Short-lived and striped; waits for its turn.
	Entry,
	/// Long-lived and unique; never waits.
	Job,
}

/// Whether locks can be taken at all here. Lets callers of [`try_lock_job`] tell "held by someone
/// else" apart from "locking does not work", where skipping work would mean nobody ever does it.
pub fn lock_is_supported() -> bool {
	static SUPPORTED: OnceLock<bool> = OnceLock::new();
	// an entry lock waits rather than fails, so `None` can only mean "unsupported"
	*SUPPORTED.get_or_init(|| dir().is_some_and(|dir| lock_in(&dir, "\0probe", LockKind::Entry).is_some()))
}

/// How long an entry lock is waited for. Indexing one module takes seconds at worst: a holder
/// taking longer is stuck, or stopped in a debugger, and waiting on it would stall this server
/// too - every server on the machine, once they queue behind it.
const ENTRY_PATIENCE: Duration = Duration::from_secs(60);

fn lock_in(dir: &Path, key: &str, kind: LockKind) -> Option<Lock> {
	lock_waiting(dir, key, kind, ENTRY_PATIENCE)
}

fn lock_waiting(dir: &Path, key: &str, kind: LockKind, patience: Duration) -> Option<Lock> {
	let mut hasher = std::collections::hash_map::DefaultHasher::new();
	key.hash(&mut hasher);
	let name = match kind {
		LockKind::Entry => format!("{:04}.lock", hasher.finish() % LOCK_STRIPES),
		LockKind::Job => format!("job-{:016x}.lock", hasher.finish()),
	};
	let locks = dir.join("locks");
	std::fs::create_dir_all(&locks).ok()?;
	let file = std::fs::OpenOptions::new()
		.create(true)
		.truncate(false)
		.write(true)
		.open(locks.join(name))
		.ok()?;
	// spelled out: from Rust 1.89 on `File` has inherent methods of the same names
	let start = std::time::Instant::now();
	loop {
		match fs4::FileExt::try_lock(&file) {
			Ok(()) => return Some(Lock(file)),
			Err(fs4::TryLockError::WouldBlock) if matches!(kind, LockKind::Entry) && start.elapsed() < patience => {
				std::thread::sleep(Duration::from_millis(10));
			}
			Err(fs4::TryLockError::WouldBlock) if matches!(kind, LockKind::Entry) => {
				warn!("{key:?} has been locked by another server for {patience:?}, going ahead without it");
				return None;
			}
			Err(_) => return None,
		}
	}
}

#[derive(Serialize, Deserialize)]
struct Header {
	/// Guards against hash collisions of the file name.
	key: String,
	fingerprint: Fingerprint,
}

fn blob_path(dir: &Path, key: &str) -> PathBuf {
	let mut hasher = std::collections::hash_map::DefaultHasher::new();
	key.hash(&mut hasher);
	dir.join(format!("{:016x}.bin", hasher.finish()))
}

/// Loads the value cached under `key` if it was built from exactly `fingerprint`.
pub fn load<T: DeserializeOwned>(key: &str, fingerprint: Fingerprint) -> Option<T> {
	load_in(&dir()?, key, fingerprint)
}

fn load_in<T: DeserializeOwned>(dir: &Path, key: &str, fingerprint: Fingerprint) -> Option<T> {
	let path = blob_path(dir, key);
	let bytes = std::fs::read(&path).ok()?;
	let result = (|| -> anyhow::Result<Option<T>> {
		let (header, blob) = postcard::take_from_bytes::<Header>(&bytes)?;
		if header.key != key || header.fingerprint != fingerprint {
			return Ok(None);
		}
		decode(blob).map(Some)
	})();
	match result {
		Ok(value) => value,
		Err(err) => {
			// truncated by a crash, or written by an incompatible build: rebuild it
			debug!("discarding unreadable cache entry {}: {err}", path.display());
			_ = std::fs::remove_file(&path);
			None
		}
	}
}

/// Whether an up-to-date entry exists for `key`, without paying for decoding it.
pub fn is_fresh(key: &str, fingerprint: Fingerprint) -> bool {
	let Some(dir) = dir() else { return false };
	let Ok(bytes) = std::fs::read(blob_path(&dir, key)) else {
		return false;
	};
	postcard::take_from_bytes::<Header>(&bytes)
		.is_ok_and(|(header, _)| header.key == key && header.fingerprint == fingerprint)
}

/// Stores `value` under `key`. Failures only cost the next startup a re-index.
pub fn store<T: Serialize>(key: &str, fingerprint: Fingerprint, value: &T) {
	if let Some(dir) = dir() {
		store_in(&dir, key, fingerprint, value);
	}
}

fn store_in<T: Serialize>(dir: &Path, key: &str, fingerprint: Fingerprint, value: &T) {
	let result = (|| -> anyhow::Result<()> {
		let header = Header {
			key: key.to_owned(),
			fingerprint,
		};
		let mut bytes = postcard::to_stdvec(&header)?;
		bytes.extend(encode(value)?);
		// Several servers may index the same module at once: write privately, then rename
		// atomically so that readers only ever observe complete blobs.
		let path = blob_path(dir, key);
		let tmp = path.with_extension(format!("tmp{}", std::process::id()));
		std::fs::File::create(&tmp)?.write_all(&bytes)?;
		std::fs::rename(&tmp, &path).inspect_err(|_| _ = std::fs::remove_file(&tmp))?;
		Ok(())
	})();
	if let Err(err) = result {
		warn!("could not cache {}: {err}", key.replace('\n', " "));
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::index::{ModuleName, PathSymbol};
	use crate::utils::MinLoc;
	use pretty_assertions::assert_eq;

	fn scratch(name: &str) -> PathBuf {
		let dir = std::env::temp_dir().join(format!("odoo-lsp-cache-test-{}-{name}", std::process::id()));
		_ = std::fs::remove_dir_all(&dir);
		std::fs::create_dir_all(&dir).unwrap();
		dir
	}

	#[derive(Serialize, Deserialize, Debug)]
	struct Sample {
		module: ModuleName,
		locations: Vec<MinLoc>,
		label: crate::ImStr,
	}

	fn sample() -> Sample {
		let root = _I("/opt/odoo/addons");
		let location = |file: &str| MinLoc {
			path: PathSymbol::strip_root(root, Path::new(&format!("/opt/odoo/addons/{file}"))),
			range: Default::default(),
		};
		Sample {
			module: _I("sale").into(),
			locations: vec![
				location("sale/models/a.py"),
				location("sale/models/b.py"),
				location("sale/models/a.py"),
			],
			label: "Sales".into(),
		}
	}

	#[test]
	fn symbols_roundtrip_through_the_string_table() {
		let value = sample();
		let decoded: Sample = decode(&encode(&value).unwrap()).unwrap();
		assert_eq!(format!("{value:?}"), format!("{decoded:?}"));
		// same strings => same interned symbols, so cached data joins up with freshly indexed data
		assert_eq!(*value.module, *decoded.module);
		assert_eq!(value.locations[0].path, decoded.locations[2].path);
	}

	#[test]
	fn each_distinct_string_is_stored_once() {
		let mut value = sample();
		let small = encode(&value).unwrap().len();
		let repeated = value.locations[0].clone();
		value.locations.extend(std::iter::repeat_n(repeated, 1000));
		let big = encode(&value).unwrap().len();
		// 1000 more locations of a known file only cost their fixed-size fields
		assert!(
			big - small < 1000 * 32,
			"string table is not deduplicating: {small} -> {big}"
		);
	}

	#[test]
	fn symbols_refuse_to_serialize_outside_of_encode() {
		assert!(postcard::to_stdvec(&sample()).is_err());
	}

	#[test]
	fn stale_or_foreign_entries_are_ignored() {
		let dir = scratch("stale");
		let file = dir.join("models.py");
		std::fs::write(&file, "class A: pass").unwrap();
		let fingerprint = |file: &Path| {
			let mut fingerprint = Fingerprint::default();
			fingerprint.add(file, &std::fs::metadata(file).unwrap());
			fingerprint
		};

		let before = fingerprint(&file);
		store_in(&dir, "sale", before, &sample());
		assert!(load_in::<Sample>(&dir, "sale", before).is_some());
		assert!(
			load_in::<Sample>(&dir, "purchase", before).is_none(),
			"other keys must miss"
		);

		// an edit changes size and/or mtime
		std::fs::write(&file, "class A:\n    _name = 'a'").unwrap();
		let after = fingerprint(&file);
		assert_ne!(before, after);
		assert!(
			load_in::<Sample>(&dir, "sale", after).is_none(),
			"edited module must be re-indexed"
		);

		// so does a new file
		let mut grown = after;
		let extra = dir.join("extra.py");
		std::fs::write(&extra, "").unwrap();
		grown.add(&extra, &std::fs::metadata(&extra).unwrap());
		assert_ne!(after, grown);
		_ = std::fs::remove_dir_all(&dir);
	}

	#[test]
	fn locks_are_exclusive_until_dropped() {
		let dir = scratch("locks");
		let held = lock_in(&dir, "root", LockKind::Job).expect("first taker gets the lock");
		// a second handle - which is what another process amounts to - is kept out
		assert!(lock_in(&dir, "root", LockKind::Job).is_none());
		drop(held);
		assert!(
			lock_in(&dir, "root", LockKind::Job).is_some(),
			"dropping must release the lock"
		);
		_ = std::fs::remove_dir_all(&dir);
	}

	#[test]
	fn waiting_for_a_lock_resumes_once_it_is_released() {
		let dir = scratch("lock-wait");
		let held = lock_in(&dir, "sale", LockKind::Entry).unwrap();
		let waiter = std::thread::spawn({
			let dir = dir.clone();
			move || lock_in(&dir, "sale", LockKind::Entry).is_some()
		});
		std::thread::sleep(Duration::from_millis(50));
		assert!(!waiter.is_finished(), "must block while the lock is held");
		drop(held);
		assert!(waiter.join().unwrap());
		_ = std::fs::remove_dir_all(&dir);
	}

	#[test]
	fn a_stuck_holder_is_waited_for_only_so_long() {
		let dir = scratch("lock-patience");
		let _stuck = lock_in(&dir, "sale", LockKind::Entry).unwrap();
		let start = std::time::Instant::now();
		assert!(lock_waiting(&dir, "sale", LockKind::Entry, Duration::from_millis(50)).is_none());
		assert!(start.elapsed() >= Duration::from_millis(50));
		_ = std::fs::remove_dir_all(&dir);
	}

	#[test]
	fn a_running_job_never_blocks_entries() {
		let dir = scratch("lock-job");
		// Whatever the hashes: a job lock held for minutes must not stall any entry, least of
		// all those of the process holding it (a second handle conflicts even in-process).
		let _job = lock_in(&dir, "root", LockKind::Job).unwrap();
		for module in 0..(2 * LOCK_STRIPES) {
			let entry = std::thread::spawn({
				let dir = dir.clone();
				move || lock_in(&dir, &format!("module-{module}"), LockKind::Entry).is_some()
			});
			assert!(entry.join().unwrap());
		}
		_ = std::fs::remove_dir_all(&dir);
	}

	#[test]
	fn locking_is_best_effort() {
		// a directory that cannot be created on any platform (its parent is a file):
		// no lock, and above all no panic
		let dir = scratch("lock-unavailable");
		let file = dir.join("not-a-directory");
		std::fs::write(&file, "").unwrap();
		assert!(lock_in(&file.join("cache"), "sale", LockKind::Entry).is_none());
		_ = std::fs::remove_dir_all(&dir);
	}

	#[test]
	fn corrupt_entries_are_discarded() {
		let dir = scratch("corrupt");
		let fingerprint = Fingerprint::default();
		store_in(&dir, "sale", fingerprint, &sample());
		let blob = blob_path(&dir, "sale");
		let bytes = std::fs::read(&blob).unwrap();
		std::fs::write(&blob, &bytes[..bytes.len() / 2]).unwrap();
		assert!(load_in::<Sample>(&dir, "sale", fingerprint).is_none());
		assert!(!blob.exists(), "a truncated blob must not be retried forever");
		_ = std::fs::remove_dir_all(&dir);
	}
}

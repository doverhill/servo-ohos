/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The persistent JavaScript bytecode cache: SpiderMonkey stencils of fetched classic scripts,
//! one file per entry, so that a later load of the same script, also after a restart, skips
//! compiling it.
//!
//! Entries are keyed by the site of the script event loop that stored them, which this process
//! adds from the [`CodeCacheClient`] the request came through, by the top-level site, and by the
//! script's filename. Script validates an entry against the fetched body before using it.
//!
//! Like the disk HTTP cache, the store survives its directory being emptied at any time, which
//! OpenHarmony does to `cacheDir`: the index is rebuilt by scanning, and a missing file is a miss.

mod entry;

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ring::digest::{SHA256, digest};
use crossbeam_channel::{Receiver, Sender};
use log::debug;
use net_traits::code_cache::{
    CodeCacheClient, CodeCacheEntry, CodeCacheEntryInfo, CodeCacheKey, CodeCacheLookup,
    CodeCacheLookupReply, CodeCacheProvider, CodeCacheRequest, CodeCacheValidation,
};
use parking_lot::Mutex;
use servo_base::generic_channel::{GenericCallback, GenericSender, GenericSharedMemory};
use servo_config::pref;

use crate::code_cache::entry::EntryHeader;

const ENTRY_EXTENSION: &str = "jsc";
const STAMP_FILE: &str = "stamp";
/// How much of an entry is read to index it at startup; longer headers are read in full.
const HEADER_READ_SIZE: usize = 4096;

/// When the cache asks script for a script's stencil.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WriteStrategy {
    /// On the first load: web view apps load the same scripts on every start.
    FirstUse,
    /// On the second load in this session, so that scripts seen once are never written.
    SecondUse,
}

/// Where the cache reads the entry that a lookup finds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LookupMode {
    /// On the thread the request arrives on, before the request returns. Only for requests from
    /// this process: they arrive on the script thread that asks.
    OnCaller,
    /// On a thread of the cache, while the script's fetch goes on. A lookup that finds no entry
    /// is still answered on the thread the request arrives on.
    OnReaderThread,
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// The total size of all entries on disk.
    pub budget: u64,
    /// The size of one entry on disk.
    pub entry_size: u64,
    pub entries: usize,
}

impl Limits {
    /// The limits for a total budget: an entry may take an eighth of it, as in Chromium's disk
    /// cache, and the entry count is capped because OpenHarmony meters files per app.
    pub fn for_budget(budget: u64) -> Self {
        Limits {
            budget,
            entry_size: budget / 8,
            entries: 2000,
        }
    }
}

/// A handle to the cache. Cloning it is cheap.
///
/// A lookup is answered on the thread its request arrives on, which with a single process is the
/// script thread that asks, so the answer is there before the request returns. With
/// [`LookupMode::OnReaderThread`], that thread only consults the index, and entries are read on
/// a thread of their own: requests from other processes arrive on the IPC router's thread, which
/// must not read files. Entries are written on the writer thread. The index is shared between
/// these threads behind a lock, which is never held while an entry's data is read, hashed or
/// written.
#[derive(Clone)]
pub struct CodeCacheStore {
    shared: Arc<Shared>,
    writes: Sender<WriteJob>,
    /// Where the lookups that find an entry go, with [`LookupMode::OnReaderThread`].
    lookups: Option<Sender<LookupJob>>,
}

enum WriteJob {
    Request {
        site: String,
        writer: u64,
        request: CodeCacheRequest,
    },
    /// Answered when every job sent before it is done.
    Sync(Sender<()>),
}

struct LookupJob {
    site: String,
    key: CodeCacheKey,
    reply: GenericSender<CodeCacheLookupReply>,
}

impl CodeCacheStore {
    /// Opens the cache the embedder configured, unless storage is temporary, the cache is
    /// disabled, or the binary has no build id to tag entries with.
    pub fn open_default() -> Option<CodeCacheStore> {
        let opts = servo_config::opts::get();
        if opts.temporary_storage || !pref!(js_code_cache_enabled) {
            return None;
        }
        let dir = opts.code_cache_dir.clone()?;
        let stamp = servo_base::build_id::build_id()?.to_vec();
        let strategy = if pref!(js_code_cache_write_on_second_use) {
            WriteStrategy::SecondUse
        } else {
            WriteStrategy::FirstUse
        };
        let budget = pref!(js_code_cache_size).max(0) as u64;
        let lookup_mode = if opts.multiprocess || pref!(js_code_cache_reader_thread) {
            LookupMode::OnReaderThread
        } else {
            LookupMode::OnCaller
        };
        let limits = Limits::for_budget(budget);
        match CodeCacheStore::open(dir, stamp, limits, strategy, lookup_mode) {
            Ok(store) => Some(store),
            Err(error) => {
                debug!("could not open the JavaScript bytecode cache: {error}");
                None
            },
        }
    }

    /// Opens or creates the cache in `dir`. Entries written under another `stamp` are deleted.
    pub fn open(
        dir: PathBuf,
        stamp: Vec<u8>,
        limits: Limits,
        strategy: WriteStrategy,
        lookup_mode: LookupMode,
    ) -> io::Result<CodeCacheStore> {
        let shared = Arc::new(Shared::open(dir, stamp, limits, strategy)?);
        let (writes, receiver) = crossbeam_channel::unbounded();
        let writer_shared = shared.clone();
        thread::Builder::new()
            .name("CodeCache".to_owned())
            .spawn(move || writer_shared.run_writes(receiver))?;
        let lookups = if lookup_mode == LookupMode::OnReaderThread {
            let (lookups, receiver) = crossbeam_channel::unbounded::<LookupJob>();
            let lookup_shared = shared.clone();
            thread::Builder::new()
                .name("CodeCacheLookup".to_owned())
                .spawn(move || {
                    while let Ok(job) = receiver.recv() {
                        let delay = pref!(js_code_cache_testing_lookup_delay_ms);
                        if delay > 0 {
                            thread::sleep(Duration::from_millis(delay as u64));
                        }
                        let _ = job.reply.send(lookup_shared.lookup(&job.site, &job.key));
                    }
                })?;
            Some(lookups)
        } else {
            None
        };
        Ok(CodeCacheStore {
            shared,
            writes,
            lookups,
        })
    }

    /// The client through which the script event loop of `site` reaches the cache. `writer`
    /// identifies that event loop, for [`CodeCacheStore::drop_written_by`].
    pub fn client(&self, site: String, writer: u64) -> Option<CodeCacheClient> {
        let shared = self.shared.clone();
        let writes = self.writes.clone();
        let lookups = self.lookups.clone();
        GenericCallback::new(move |request| match request {
            Ok(CodeCacheRequest::Lookup { key, reply }) => match &lookups {
                Some(lookups) => match shared.lookup_without_entry(&site, &key) {
                    Some(miss) => {
                        let _ = reply.send(miss);
                    },
                    None => {
                        let _ = lookups.send(LookupJob {
                            site: site.clone(),
                            key,
                            reply,
                        });
                    },
                },
                None => {
                    let _ = reply.send(shared.lookup(&site, &key));
                },
            },
            Ok(request) => {
                if let CodeCacheRequest::Store { stencil, .. } = &request &&
                    !shared.accept_queued_bytes(stencil.len() as u64)
                {
                    return debug!("the code cache has too many stencils to write");
                }
                let _ = writes.send(WriteJob::Request {
                    site: site.clone(),
                    writer,
                    request,
                });
            },
            Err(error) => debug!("bad code cache request: {error:?}"),
        })
        .ok()
    }

    /// Waits until the writer thread has handled the requests it has received so far.
    fn wait_for_writes(&self) {
        let (sender, receiver) = crossbeam_channel::bounded(1);
        if self.writes.send(WriteJob::Sync(sender)).is_ok() {
            let _ = receiver.recv();
        }
    }

    /// Removes every entry. Stencils encoded for lookups made before this are dropped when they
    /// arrive.
    pub fn clear(&self) {
        self.wait_for_writes();
        self.shared.clear();
    }

    /// The entries, after the stores received so far.
    pub fn entries(&self) -> Vec<CodeCacheEntryInfo> {
        self.wait_for_writes();
        self.shared.entry_infos()
    }

    /// Removes the entries that the event loop `writer` stored in this session, for when its
    /// process crashed and what it stored can no longer be trusted.
    pub fn drop_written_by(&self, writer: u64) {
        self.wait_for_writes();
        self.shared.drop_written_by(writer);
    }
}

impl CodeCacheProvider for CodeCacheStore {
    fn client(&self, site: String, writer: u64) -> Option<CodeCacheClient> {
        CodeCacheStore::client(self, site, writer)
    }

    fn drop_written_by(&self, writer: u64) {
        CodeCacheStore::drop_written_by(self, writer)
    }
}

struct Indexed {
    site: String,
    key: CodeCacheKey,
    entry_id: u64,
    size: u64,
    last_use: u64,
    /// The event loop that wrote the entry, if it did so in this session.
    writer: Option<u64>,
    uses: u64,
}

/// What the cache's threads share.
struct Shared {
    dir: PathBuf,
    stamp: Vec<u8>,
    limits: Limits,
    strategy: WriteStrategy,
    /// Entry files are only renamed into place and removed with this lock held, so the index
    /// names the files that exist. Reading a file needs no lock: a rename replaces an entry
    /// atomically, and a file removed in the meantime is a miss.
    index: Mutex<Index>,
    /// The size of the stencils that wait for the writer thread, which is kept below the budget:
    /// a client can send them faster than they are written.
    queued_bytes: AtomicU64,
}

#[derive(Default)]
struct Index {
    generation: u64,
    entries: HashMap<String, Indexed>,
    total_size: u64,
    /// A logical clock for least-recently-used eviction.
    clock: u64,
    next_entry_id: u64,
    /// Entries looked up once, for [`WriteStrategy::SecondUse`].
    seen: HashMap<String, u64>,
}

impl Shared {
    fn open(
        dir: PathBuf,
        stamp: Vec<u8>,
        limits: Limits,
        strategy: WriteStrategy,
    ) -> io::Result<Shared> {
        fs::create_dir_all(&dir)?;
        let stamp_matches = fs::read(dir.join(STAMP_FILE)).is_ok_and(|stored| stored == stamp);
        if !stamp_matches {
            remove_entries(&dir);
            fs::write(dir.join(STAMP_FILE), &stamp)?;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let shared = Shared {
            dir,
            stamp,
            limits,
            strategy,
            index: Mutex::new(Index {
                next_entry_id: (now.as_secs() << 24) ^ u64::from(now.subsec_nanos()),
                ..Default::default()
            }),
            queued_bytes: AtomicU64::new(0),
        };
        shared.scan();
        Ok(shared)
    }

    /// Rebuilds the index from the directory, oldest modification first, and deletes files that
    /// are not complete entries of this build.
    fn scan(&self) {
        let Ok(read_dir) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut found = Vec::new();
        for dir_entry in read_dir.flatten() {
            let path = dir_entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name == STAMP_FILE {
                continue;
            }
            let indexed = path
                .extension()
                .is_some_and(|extension| extension == ENTRY_EXTENSION)
                .then(|| self.read_index_entry(&path))
                .flatten();
            match indexed {
                Some((indexed, modified)) => found.push((name.to_owned(), indexed, modified)),
                None => {
                    let _ = fs::remove_file(&path);
                },
            }
        }
        found.sort_by_key(|(_, _, modified)| *modified);
        let mut index = self.index.lock();
        for (name, mut indexed, _) in found {
            index.clock += 1;
            indexed.last_use = index.clock;
            index.total_size += indexed.size;
            index.entries.insert(name, indexed);
        }
        self.evict_to_limits(&mut index, None);
    }

    fn read_index_entry(&self, path: &Path) -> Option<(Indexed, SystemTime)> {
        let mut file = File::open(path).ok()?;
        let metadata = file.metadata().ok()?;
        let mut prefix = vec![0; HEADER_READ_SIZE.min(metadata.len() as usize)];
        file.read_exact(&mut prefix).ok()?;
        let header_length = entry::header_length(&prefix)?;
        if header_length as u64 > metadata.len() {
            return None;
        }
        if header_length > prefix.len() {
            prefix.resize(header_length, 0);
            File::open(path).ok()?.read_exact(&mut prefix).ok()?;
        }
        let (header, stencil_start) = entry::decode_header(&prefix)?;
        let expected_size = (stencil_start as u64)
            .checked_add(header.stencil_length)?
            .checked_add(32)?;
        if header.stamp != self.stamp ||
            metadata.len() != expected_size ||
            entry_file_name(&header.site, &header.key) != path.file_name()?.to_str()?
        {
            return None;
        }
        let indexed = Indexed {
            site: header.site,
            key: header.key,
            entry_id: header.entry_id,
            size: metadata.len(),
            last_use: 0,
            writer: None,
            uses: 0,
        };
        Some((indexed, metadata.modified().unwrap_or(UNIX_EPOCH)))
    }

    fn run_writes(&self, jobs: Receiver<WriteJob>) {
        while let Ok(job) = jobs.recv() {
            match job {
                WriteJob::Request {
                    site,
                    writer,
                    request,
                } => self.handle(site, writer, request),
                WriteJob::Sync(done) => {
                    let _ = done.send(());
                },
            }
        }
    }

    /// Counts a stencil of `size` bytes as waiting for the writer thread, unless that takes the
    /// waiting stencils over the budget.
    fn accept_queued_bytes(&self, size: u64) -> bool {
        let mut queued = self.queued_bytes.load(Ordering::Relaxed);
        loop {
            let Some(total) = queued
                .checked_add(size)
                .filter(|total| *total <= self.limits.budget)
            else {
                return false;
            };
            match self.queued_bytes.compare_exchange_weak(
                queued,
                total,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(current) => queued = current,
            }
        }
    }

    /// Handles a request other than a lookup, on the writer thread.
    fn handle(&self, site: String, writer: u64, request: CodeCacheRequest) {
        match request {
            CodeCacheRequest::Lookup { key, reply } => {
                let _ = reply.send(self.lookup(&site, &key));
            },
            CodeCacheRequest::Store {
                key,
                validation,
                stencil,
                generation,
            } => {
                self.store(site, writer, key, validation, &stencil, generation);
                self.queued_bytes
                    .fetch_sub(stencil.len() as u64, Ordering::Relaxed);
            },
            CodeCacheRequest::Used { key, entry_id } => {
                let name = entry_file_name(&site, &key);
                let mut index = self.index.lock();
                index.clock += 1;
                let clock = index.clock;
                if let Some(indexed) = index.entries.get_mut(&name) &&
                    indexed.entry_id == entry_id
                {
                    indexed.last_use = clock;
                    indexed.uses += 1;
                    if let Ok(file) = File::options().write(true).open(self.dir.join(&name)) {
                        let _ = file.set_modified(SystemTime::now());
                    }
                }
            },
            CodeCacheRequest::Evict { key, entry_id } => {
                let name = entry_file_name(&site, &key);
                let mut index = self.index.lock();
                if index
                    .entries
                    .get(&name)
                    .is_some_and(|indexed| indexed.entry_id == entry_id)
                {
                    self.remove(&mut index, &name);
                }
            },
            CodeCacheRequest::Forget { key } => {
                let name = entry_file_name(&site, &key);
                let mut index = self.index.lock();
                if index.entries.contains_key(&name) {
                    self.remove(&mut index, &name);
                }
            },
        }
    }

    fn lookup(&self, site: &str, key: &CodeCacheKey) -> CodeCacheLookupReply {
        let name = entry_file_name(site, key);
        let indexed_id = self
            .index
            .lock()
            .entries
            .get(&name)
            .map(|indexed| indexed.entry_id);
        let entry = indexed_id.and_then(|_| self.read_entry(&name, site, key));

        let mut index = self.index.lock();
        let lookup = match entry {
            Some(entry) => {
                index.clock += 1;
                let clock = index.clock;
                if let Some(indexed) = index.entries.get_mut(&name) {
                    indexed.last_use = clock;
                }
                CodeCacheLookup::Hit(entry)
            },
            None => {
                // Unless the entry that could not be read was replaced in the meantime.
                if indexed_id.is_some() &&
                    index.entries.get(&name).map(|indexed| indexed.entry_id) == indexed_id
                {
                    self.remove(&mut index, &name);
                }
                CodeCacheLookup::Miss {
                    produce: self.wants_stencil(&mut index, name),
                }
            },
        };
        CodeCacheLookupReply {
            generation: index.generation,
            max_size: self.limits.entry_size,
            lookup,
        }
    }

    /// The answer to a lookup if the index has no entry for it, without reading any file.
    fn lookup_without_entry(&self, site: &str, key: &CodeCacheKey) -> Option<CodeCacheLookupReply> {
        let name = entry_file_name(site, key);
        let mut index = self.index.lock();
        if index.entries.contains_key(&name) {
            return None;
        }
        Some(CodeCacheLookupReply {
            generation: index.generation,
            max_size: self.limits.entry_size,
            lookup: CodeCacheLookup::Miss {
                produce: self.wants_stencil(&mut index, name),
            },
        })
    }

    /// Whether the cache asks for the stencil of the entry `name`, which it does not have.
    fn wants_stencil(&self, index: &mut Index, name: String) -> bool {
        match self.strategy {
            WriteStrategy::FirstUse => true,
            WriteStrategy::SecondUse => {
                index.clock += 1;
                let clock = index.clock;
                let seen_before = index.seen.insert(name, clock).is_some();
                if index.seen.len() > self.limits.entries &&
                    let Some(oldest) = index
                        .seen
                        .iter()
                        .min_by_key(|(_, last_use)| **last_use)
                        .map(|(name, _)| name.clone())
                {
                    index.seen.remove(&oldest);
                }
                seen_before
            },
        }
    }

    fn read_entry(&self, name: &str, site: &str, key: &CodeCacheKey) -> Option<CodeCacheEntry> {
        let bytes = fs::read(self.dir.join(name)).ok()?;
        let (header, stencil) = entry::decode(&bytes)?;
        if header.stamp != self.stamp || header.site != site || header.key != *key {
            return None;
        }
        Some(CodeCacheEntry {
            entry_id: header.entry_id,
            validation: header.validation,
            stencil: GenericSharedMemory::from_bytes(&bytes[stencil]),
        })
    }

    fn store(
        &self,
        site: String,
        writer: u64,
        key: CodeCacheKey,
        validation: CodeCacheValidation,
        stencil: &[u8],
        generation: u64,
    ) {
        if stencil.is_empty() || stencil.len() as u64 > self.limits.entry_size {
            debug!(
                "not caching the stencil of {}: {} bytes",
                key.filename,
                stencil.len()
            );
            return;
        }
        let entry_id = {
            let mut index = self.index.lock();
            if index.generation != generation {
                return;
            }
            index.next_entry_id = index.next_entry_id.wrapping_add(1);
            index.next_entry_id
        };
        let header = EntryHeader {
            stamp: self.stamp.clone(),
            site,
            key,
            validation,
            entry_id,
            stencil_length: stencil.len() as u64,
        };
        let bytes = entry::encode(&header, stencil);
        if bytes.len() as u64 > self.limits.entry_size {
            debug!(
                "not caching the stencil of {}: {} bytes",
                header.key.filename,
                bytes.len()
            );
            return;
        }
        let name = entry_file_name(&header.site, &header.key);
        let temporary = match self.write_temporary(&name, &bytes) {
            Ok(temporary) => temporary,
            Err(error) => {
                debug!("could not write a code cache entry: {error}");
                return;
            },
        };

        let mut index = self.index.lock();
        // The cache was cleared while the entry was written.
        if index.generation != generation || fs::rename(&temporary, self.dir.join(&name)).is_err() {
            let _ = fs::remove_file(&temporary);
            return;
        }
        if let Some(old) = index.entries.remove(&name) {
            index.total_size -= old.size;
        }
        index.clock += 1;
        index.total_size += bytes.len() as u64;
        let last_use = index.clock;
        index.entries.insert(
            name.clone(),
            Indexed {
                site: header.site,
                key: header.key,
                entry_id: header.entry_id,
                size: bytes.len() as u64,
                last_use,
                writer: Some(writer),
                uses: 0,
            },
        );
        self.evict_to_limits(&mut index, Some(&name));
    }

    /// Writes `bytes` to the temporary file of the entry `name`, for the caller to rename into
    /// place, so that a reader never sees a partial entry. Recreates the directory if it was
    /// removed.
    fn write_temporary(&self, name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
        let temporary = self.dir.join(format!("{name}.tmp"));
        if let Err(error) = fs::write(&temporary, bytes) {
            if error.kind() != io::ErrorKind::NotFound {
                let _ = fs::remove_file(&temporary);
                return Err(error);
            }
            fs::create_dir_all(&self.dir)?;
            fs::write(self.dir.join(STAMP_FILE), &self.stamp)?;
            fs::write(&temporary, bytes).inspect_err(|_| {
                let _ = fs::remove_file(&temporary);
            })?;
        }
        Ok(temporary)
    }

    /// Removes least recently used entries until the cache is within its limits, sparing `keep`.
    fn evict_to_limits(&self, index: &mut Index, keep: Option<&str>) {
        while index.total_size > self.limits.budget || index.entries.len() > self.limits.entries {
            let Some(oldest) = index
                .entries
                .iter()
                .filter(|(name, _)| Some(name.as_str()) != keep)
                .min_by_key(|(_, indexed)| indexed.last_use)
                .map(|(name, _)| name.clone())
            else {
                break;
            };
            self.remove(index, &oldest);
        }
    }

    fn remove(&self, index: &mut Index, name: &str) {
        if let Some(indexed) = index.entries.remove(name) {
            index.total_size -= indexed.size;
        }
        let _ = fs::remove_file(self.dir.join(name));
    }

    fn clear(&self) {
        let mut index = self.index.lock();
        index.generation += 1;
        index.entries.clear();
        index.seen.clear();
        index.total_size = 0;
        remove_entries(&self.dir);
    }

    fn drop_written_by(&self, writer: u64) {
        let mut index = self.index.lock();
        let names: Vec<_> = index
            .entries
            .iter()
            .filter(|(_, indexed)| indexed.writer == Some(writer))
            .map(|(name, _)| name.clone())
            .collect();
        for name in names {
            self.remove(&mut index, &name);
        }
    }

    fn entry_infos(&self) -> Vec<CodeCacheEntryInfo> {
        let mut infos: Vec<_> = self
            .index
            .lock()
            .entries
            .values()
            .map(|indexed| CodeCacheEntryInfo {
                site: indexed.site.clone(),
                top_level_site: indexed.key.top_level_site.clone(),
                filename: indexed.key.filename.clone(),
                size: indexed.size,
                uses: indexed.uses,
            })
            .collect();
        infos.sort_by(|a, b| (&a.filename, &a.site).cmp(&(&b.filename, &b.site)));
        infos
    }
}

/// The file name of an entry: a hash of its full key. The header repeats the key, which is
/// compared on every read.
fn entry_file_name(site: &str, key: &CodeCacheKey) -> String {
    let mut input = Vec::new();
    for part in [site, &key.top_level_site, &key.filename] {
        input.extend_from_slice(part.as_bytes());
        input.push(0);
    }
    let hash = digest(&SHA256, &input);
    let hex: String = hash.as_ref()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{hex}.{ENTRY_EXTENSION}")
}

/// Deletes everything in `dir` but the stamp file.
fn remove_entries(dir: &Path) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    for dir_entry in read_dir.flatten() {
        if dir_entry.file_name() != STAMP_FILE {
            let _ = fs::remove_file(dir_entry.path());
        }
    }
}

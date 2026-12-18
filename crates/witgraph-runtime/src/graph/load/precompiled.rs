//! Saving a [`PreparedComponent`] and loading it back without compiling.
//!
//! A saved component is [`MAGIC`], the length of a JSON [`Saved`] as a
//! little-endian `u32`, that JSON, and wasmtime's serialized component,
//! which carries its own check of the wasmtime version and engine settings.

#[cfg(feature = "compile")]
use std::fs::{self, File};
#[cfg(feature = "compile")]
use std::io::{self, Write};
#[cfg(feature = "compile")]
use std::path::{Path, PathBuf};
#[cfg(feature = "compile")]
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::{Deserialize, Serialize};
#[cfg(feature = "compile")]
use sha2::{Digest, Sha256};
use wasmtime::Engine;
use wasmtime::component::Component;
use witgraph_ir::{Capability, ComponentContract, LinkKey};
#[cfg(feature = "compile")]
use witgraph_wit::Artifact;
#[cfg(feature = "compile")]
use witgraph_wit::compose::LinkedProvider;
use witgraph_wit::hash::content_hash;

use super::{Parts, PreparedComponent, validate_engine};
use crate::error::LoadError;

/// What a saved component starts with; the last byte is the format's version.
const MAGIC: &[u8; 8] = b"witgrap\x01";

/// What a saved component holds besides its code: its [`Parts`], with the
/// contract reduced to its hash, as contracts are never serialized.
#[derive(Serialize, Deserialize)]
struct Saved {
    contract_hash: String,
    export: String,
    links: Vec<LinkKey>,
    capabilities: Vec<Capability>,
    components: usize,
    source: Option<String>,
}

impl PreparedComponent {
    /// The component as bytes for [`deserialize`](Self::deserialize) to load
    /// in another process, without its contract, which that process has
    /// again from its WIT.
    ///
    /// # Compatibility
    ///
    /// The bytes are native code, for this build and machine only. They load
    /// only with the exact same wasmtime version (`50.0.0` does not load
    /// `50.0.1`'s), architecture and operating system, compiler settings,
    /// and engine settings, on a CPU with the features they were compiled to
    /// use. So keep the component's `.wasm` as the source, and treat these
    /// bytes as a build output: updating wasmtime makes them stale.
    pub fn serialize(&self) -> Result<Vec<u8>, LoadError> {
        let bad = |what: &str, e: &dyn std::fmt::Display| LoadError::BadComponent {
            component: Box::new(self.parts.contract.id.clone()),
            message: format!("failed to save {what}: {e}"),
        };
        let parts = &self.parts;
        let saved = serde_json::to_vec(&Saved {
            contract_hash: content_hash(&parts.contract),
            export: parts.export.clone(),
            links: parts.links.clone(),
            capabilities: parts.capabilities.clone(),
            components: parts.components,
            source: parts.source.clone(),
        })
        .map_err(|e| bad("its description", &e))?;
        let length = u32::try_from(saved.len()).map_err(|e| bad("its description", &e))?;
        let code = self
            .component
            .serialize()
            .map_err(|e| bad("its code", &format!("{e:#}")))?;
        let mut bytes = Vec::with_capacity(MAGIC.len() + 4 + saved.len() + code.len());
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&length.to_le_bytes());
        bytes.extend_from_slice(&saved);
        bytes.extend_from_slice(&code);
        Ok(bytes)
    }

    /// Loads a component saved by [`serialize`](Self::serialize), for
    /// `engine` and `contract`, without compiling it or looking at its WIT.
    ///
    /// Bytes that are not a saved component, or whose code does not fit this
    /// wasmtime or `engine`'s settings (see [`serialize`](Self::serialize)),
    /// are a [`LoadError::BadComponent`]: engines made from different
    /// [`RuntimeConfig`](super::RuntimeConfig)s can differ. Bytes saved for another contract are a
    /// [`LoadError::ContractMismatch`]; an engine that cannot run a graph is
    /// an `InvalidConfig` ([`LoadError::Runtime`]).
    ///
    /// # Safety
    ///
    /// The bytes are run as native code, and nothing can check that code:
    /// see [`Component::deserialize`]. The compatibility checks catch
    /// mistakes, not tampering. The bytes must come from
    /// [`serialize`](Self::serialize), by way of storage only you can write to.
    pub unsafe fn deserialize(
        engine: &Engine,
        contract: &ComponentContract,
        bytes: &[u8],
    ) -> Result<Self, LoadError> {
        validate_engine(engine)?;
        let bad = |message: String| LoadError::BadComponent {
            component: Box::new(contract.id.clone()),
            message,
        };
        let not_saved = || bad("these bytes are not a saved component of this version".into());
        let rest = bytes.strip_prefix(MAGIC).ok_or_else(not_saved)?;
        let (length, rest) = rest.split_first_chunk::<4>().ok_or_else(not_saved)?;
        let length = u32::from_le_bytes(*length) as usize;
        let (saved, code) = rest.split_at_checked(length).ok_or_else(not_saved)?;
        let saved: Saved = serde_json::from_slice(saved).map_err(|_| not_saved())?;
        if saved.contract_hash != content_hash(contract) {
            return Err(LoadError::ContractMismatch {
                component: Box::new(contract.id.clone()),
                message: "it was saved for another contract".into(),
            });
        }
        // SAFETY: passed on to the caller.
        let component = unsafe { Component::deserialize(engine, code) }
            .map_err(|e| bad(format!("failed to load its code: {e:#}")))?;
        Ok(Self {
            parts: Parts {
                contract: contract.clone(),
                export: saved.export,
                links: saved.links,
                capabilities: saved.capabilities,
                components: saved.components,
                source: saved.source,
            },
            component,
        })
    }
}

#[cfg(feature = "compile")]
impl PreparedComponent {
    /// Loads the component saved at `path` if it is still good, and
    /// otherwise compiles `bytes` with `links` and saves the result there.
    ///
    /// A file is still good if [`deserialize`](Self::deserialize) accepts it
    /// and it was prepared from these very bytes and links, which a changed
    /// component with the same contract is not. A file that is missing,
    /// unreadable, damaged or stale (see [`serialize`](Self::serialize)'s
    /// compatibility) is replaced, in one step, so a process reading it never
    /// sees half a file.
    ///
    /// Compiling reports what [`linked`](Self::linked) reports. An engine
    /// that cannot run a graph is an `InvalidConfig` ([`LoadError::Runtime`]).
    /// A result that cannot be saved is a [`LoadError::BadComponent`], rather
    /// than a graph that silently compiles on every start. Like `linked` it
    /// runs synchronously, and it can take as long.
    ///
    /// # Safety
    ///
    /// As for [`deserialize`](Self::deserialize): the file at `path` is run
    /// as native code, so only you may be able to write to it.
    pub unsafe fn load_or_compile(
        engine: &Engine,
        contract: &ComponentContract,
        artifact: Artifact<'_>,
        links: &[LinkedProvider<'_>],
        path: impl AsRef<Path>,
    ) -> Result<Self, LoadError> {
        let path = path.as_ref();
        let source = source_hash(artifact.bytes, links);
        if let Ok(saved) = fs::read(path) {
            // SAFETY: passed on to the caller.
            match unsafe { Self::deserialize(engine, contract, &saved) } {
                Ok(prepared) if prepared.parts.source.as_ref() == Some(&source) => {
                    return Ok(prepared);
                }
                // Compiling on this engine would fail too.
                Err(error @ LoadError::Runtime(_)) => return Err(error),
                Ok(_) | Err(_) => {}
            }
        }
        let prepared = Self::linked(engine, contract, artifact, links)?;
        save(path, &prepared.serialize()?).map_err(|e| LoadError::BadComponent {
            component: Box::new(contract.id.clone()),
            message: format!("failed to save it to `{}`: {e}", path.display()),
        })?;
        Ok(prepared)
    }

    /// The component, knowing what it was prepared from.
    pub(super) fn with_source(self, bytes: &[u8], links: &[LinkedProvider<'_>]) -> Self {
        Self {
            parts: Parts {
                source: Some(source_hash(bytes, links)),
                ..self.parts
            },
            ..self
        }
    }
}

/// A hash of what a component is prepared from: its bytes, and each link
/// with its provider's bytes, in any order.
#[cfg(feature = "compile")]
fn source_hash(bytes: &[u8], links: &[LinkedProvider<'_>]) -> String {
    let mut hash = Sha256::new();
    let mut field = |field: &[u8]| {
        hash.update((field.len() as u64).to_le_bytes());
        hash.update(field);
    };
    field(bytes);
    let mut links: Vec<_> = links.iter().collect();
    links.sort_by_key(|link| (link.import, link.provider, link.export));
    for link in links {
        field(link.import.as_bytes());
        field(link.provider.to_string().as_bytes());
        field(link.export.as_bytes());
        field(link.bytes);
    }
    hex::encode(hash.finalize())
}

/// Writes `bytes` to `path` in one step: to a file beside it, then renamed.
#[cfg(feature = "compile")]
fn save(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let temporary = PathBuf::from(temporary);
    let written = File::create(&temporary)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&temporary, path));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

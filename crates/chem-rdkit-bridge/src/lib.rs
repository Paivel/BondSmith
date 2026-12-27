//! `chem-rdkit-bridge`: lazy, run-time-loaded bridge to BondSmith's single bundled
//! `libchem_rdkit` (pinned RDKit + Schrodinger CoordGen + IUPAC InChI, see
//! `native/rdkit-bridge/`), plus pure-Rust formula / mass math.
//!
//! * Nothing native is linked at build time: `cargo check` never touches CMake or RDKit.
//! * The library is located and loaded on first use ([`bridge`]) or eagerly on a worker
//!   thread ([`init_in_background`]) so app start-up never waits for it.
//! * Search order: `$BONDSMITH_RDKIT_LIB` (file or directory), then next to the executable
//!   (`./`, `lib/`, `../Frameworks/`, `../lib/`, `Frameworks/`), then, in debug builds, the
//!   in-repo dev build `native/rdkit-bridge/build/dist/lib/`.
//!
//! ```no_run
//! let rd = chem_rdkit_bridge::bridge()?;
//! let mol = rd.from_smiles("CC(C)Cc1ccc(cc1)[C@H](C)C(=O)O")?; // (S)-ibuprofen
//! let props = mol.properties()?;
//! println!("{} {:.6} {:?}", props.hill_formula, props.monoisotopic_mass, props.inchikey);
//! # Ok::<(), chem_rdkit_bridge::BridgeError>(())
//! ```

pub mod conformer_etkdg;
pub mod descriptors;
mod error;
mod ffi;
pub mod isotope;
pub mod mass;
mod types;

use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;

pub use error::{BridgeError, MassError, StatusCode};
pub use ffi::{EXPECTED_ABI_VERSION, LIB_ENV_VAR, RdkitBridge, candidate_paths, library_file_name};
pub use mass::{AdductMasses, Composition, ELECTRON_MASS_U, Nuclide};
pub use types::{
    Atom2D, Bond2D, BondKind, BondStereo, ChiralTag, CipAssignment, CipLabel, Layout, Molecule2D,
    MoleculeProperties, StereoElement, StereoKind, StereoSpecified, WedgeKind,
};

static BRIDGE: OnceLock<RdkitBridge> = OnceLock::new();
static INIT_LOCK: Mutex<()> = Mutex::new(());
static LAST_ERROR: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn last_error_slot() -> &'static Mutex<Option<String>> {
    LAST_ERROR.get_or_init(|| Mutex::new(None))
}

fn get_or_try_init_bridge<'a, T, F>(
    slot: &'a OnceLock<T>,
    init_lock: &Mutex<()>,
    last_err: &Mutex<Option<String>>,
    discover: F,
) -> Result<&'a T, BridgeError>
where
    F: FnOnce() -> Result<T, BridgeError>,
{
    if let Some(b) = slot.get() {
        return Ok(b);
    }
    let _guard = init_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(b) = slot.get() {
        return Ok(b);
    }
    match discover() {
        Ok(b) => {
            *last_err
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            let _ = slot.set(b);
            Ok(slot.get().expect("OnceLock just initialized"))
        }
        Err(e) => {
            let msg = e.to_string();
            *last_err
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(msg.clone());
            Err(BridgeError::Unavailable(msg))
        }
    }
}

/// The process-wide bridge, loading `libchem_rdkit` on first call.
///
/// Only a successful load is cached for the lifetime of the process: if discovery fails
/// (e.g. `BONDSMITH_RDKIT_LIB` is not set yet or the library has not been installed yet),
/// the error is returned without caching the failure so subsequent calls can retry cleanly.
pub fn bridge() -> Result<&'static RdkitBridge, BridgeError> {
    get_or_try_init_bridge(&BRIDGE, &INIT_LOCK, last_error_slot(), RdkitBridge::discover)
}

/// Returns the most recent discovery or load error recorded by [`bridge`], if any.
///
/// Cleared automatically once `libchem_rdkit` loads successfully.
pub fn last_error() -> Option<String> {
    last_error_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// True once the bridge has been loaded successfully (never blocks).
pub fn is_loaded() -> bool {
    BRIDGE.get().is_some()
}

/// Starts loading the library on a background thread (call after the first window
/// paint). Joining the handle is optional; [`bridge`] blocks only if loading is still in
/// flight.
pub fn init_in_background() -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("chem-rdkit-init".into())
        .spawn(|| {
            let _ = bridge();
        })
        .expect("failed to spawn chem-rdkit-init thread")
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn failed_discovery_does_not_poison_subsequent_attempts() {
        let slot: OnceLock<u32> = OnceLock::new();
        let lock = Mutex::new(());
        let last_err: Mutex<Option<String>> = Mutex::new(None);
        let attempts = AtomicUsize::new(0);

        let first = get_or_try_init_bridge(&slot, &lock, &last_err, || {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err(BridgeError::LibraryNotFound { searched: Vec::new() })
        });
        assert!(matches!(first, Err(BridgeError::Unavailable(_))));
        assert!(slot.get().is_none());
        assert!(
            last_err
                .lock()
                .unwrap()
                .as_deref()
                .is_some_and(|m| m.contains("libchem_rdkit not found"))
        );

        let second = get_or_try_init_bridge(&slot, &lock, &last_err, || {
            attempts.fetch_add(1, Ordering::SeqCst);
            Ok(42u32)
        });
        assert_eq!(second.expect("retry must succeed"), &42);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert!(last_err.lock().unwrap().is_none());

        // Subsequent calls hit the fast lock-free OnceLock path without re-running discovery.
        let third = get_or_try_init_bridge(&slot, &lock, &last_err, || {
            attempts.fetch_add(1, Ordering::SeqCst);
            Ok(99u32)
        });
        assert_eq!(third.expect("cached value"), &42);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert!(last_err.lock().unwrap().is_none());
    }
}

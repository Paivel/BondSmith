//! Locating, loading and calling `libchem_rdkit` through its pure C ABI.
//!
//! This is the only module that contains `unsafe` code. Invariants relied upon:
//! * on desktop, every function pointer is resolved from `RdkitBridge::lib`, which is stored in
//!   the same struct and therefore outlives the pointers;
//! * on iOS with `bondsmith_ios_static_rdkit`, the C ABI entry points are statically linked
//!   from `ChemRdkit.xcframework` (`libchem_rdkit.a`) (with `chem_bridge_embed_conformers_json`
//!   enabled automatically when `bondsmith_ios_static_etkdg` is detected in the archive);
//! * every pointer the library hands out is released with the library's own
//!   `chem_bridge_free_string` / `chem_bridge_free_buffer` (no cross-allocator frees);
//! * the library catches all C++ exceptions, so no unwinding crosses the boundary.
#![allow(unsafe_code)]

/// C ABI revision this crate understands (`CHEM_BRIDGE_ABI_VERSION`).
pub const EXPECTED_ABI_VERSION: u32 = 1;

/// Environment variable that overrides library discovery (file or directory).
pub const LIB_ENV_VAR: &str = "BONDSMITH_RDKIT_LIB";

/// Upper bound on raw coordinate buffer bytes returned by `chem_bridge_smiles_coords_f32`
/// (`20_000` atoms × 2 `f32` coords × 4 bytes = 160 KiB).
#[cfg(any(
    not(any(target_os = "ios", target_arch = "wasm32")),
    bondsmith_ios_static_rdkit
))]
const MAX_COORDS_BYTES: usize = 20_000 * 8;

/// Decodes an interleaved little-endian `[f32; 2]` buffer returned by `chem_bridge_smiles_coords_f32`,
/// rejecting oversized buffers, trailing non-multiple-of-8 bytes, and non-finite coordinates.
#[cfg(any(
    not(any(target_os = "ios", target_arch = "wasm32")),
    bondsmith_ios_static_rdkit
))]
fn decode_smiles_coords_bytes(bytes: &[u8]) -> Result<Vec<[f32; 2]>, crate::error::BridgeError> {
    use crate::error::{BridgeError, StatusCode};

    if bytes.len() > MAX_COORDS_BYTES {
        return Err(BridgeError::Native {
            code: StatusCode::Internal,
            message: format!(
                "coordinate buffer length {} exceeds limit {MAX_COORDS_BYTES}",
                bytes.len()
            ),
        });
    }
    if !bytes.len().is_multiple_of(8) {
        return Err(BridgeError::Native {
            code: StatusCode::Internal,
            message: format!(
                "coordinate buffer length {} is not a multiple of 8 bytes",
                bytes.len()
            ),
        });
    }
    let mut coords = Vec::with_capacity(bytes.len() / 8);
    for chunk in bytes.as_chunks::<8>().0 {
        let x = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let y = f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        if !x.is_finite() || !y.is_finite() {
            return Err(BridgeError::Native {
                code: StatusCode::Internal,
                message: "libchem_rdkit returned non-finite 2D coordinates".to_owned(),
            });
        }
        coords.push([x, y]);
    }
    Ok(coords)
}

/// Validates, decodes, and frees a raw coordinate buffer returned by `libchem_rdkit`.
///
/// Enforces `len <= MAX_COORDS_BYTES` before calling [`std::slice::from_raw_parts`] so an
/// oversized or bogus length (e.g. `> isize::MAX`) cannot cause UB, while always freeing
/// `buf` when non-null.
///
/// # Safety
/// If `buf` is non-null, `free_buf(buf)` must be valid to call once, and whenever
/// `0 < len <= MAX_COORDS_BYTES`, `buf` must be valid for reads of `len` bytes.
#[cfg(any(
    not(any(target_os = "ios", target_arch = "wasm32")),
    bondsmith_ios_static_rdkit
))]
unsafe fn decode_and_free_coords_buffer(
    buf: *mut u8,
    len: usize,
    free_buf: impl FnOnce(*mut u8),
) -> Result<Vec<[f32; 2]>, crate::error::BridgeError> {
    use crate::error::{BridgeError, StatusCode};

    let coords = if buf.is_null() || len == 0 {
        Ok(Vec::new())
    } else if len > MAX_COORDS_BYTES {
        Err(BridgeError::Native {
            code: StatusCode::Internal,
            message: format!(
                "coordinate buffer length {len} exceeds limit {MAX_COORDS_BYTES}"
            ),
        })
    } else {
        // SAFETY: caller guarantees `len` readable bytes at `buf`, and we verified
        // `len <= MAX_COORDS_BYTES` (well below `isize::MAX`) above.
        let bytes = unsafe { std::slice::from_raw_parts(buf, len) };
        decode_smiles_coords_bytes(bytes)
    };
    if !buf.is_null() {
        free_buf(buf);
    }
    coords
}

/// Normalizes a Rust `u32` seed into a strictly positive `c_int` for RDKit ETKDGv3.
///
/// RDKit treats negative seeds as unseeded and computes per-conformer seeds as
/// `(ci + 1) * randomSeed`, which collapses `randomSeed == 0` to a single unique conformer.
/// Mapping `0` (and `0x8000_0000` after masking) to `0x517c_c1b7` matches `chem_bridge.cpp`
/// and guarantees strictly positive deterministic multi-conformer sampling.
#[cfg(any(
    not(any(target_os = "ios", target_arch = "wasm32")),
    bondsmith_ios_static_etkdg
))]
fn normalize_etkdg_seed(seed: u32) -> std::ffi::c_int {
    let masked = seed & 0x7fff_ffff;
    let positive = if masked == 0 { 0x517c_c1b7 } else { masked };
    positive as std::ffi::c_int
}

#[cfg(not(any(target_os = "ios", target_arch = "wasm32")))]
mod desktop {
    use std::ffi::{CStr, CString, c_char, c_int};
    use std::path::{Path, PathBuf};

    use libloading::Library;

    use super::{EXPECTED_ABI_VERSION, LIB_ENV_VAR};
    use crate::error::{BridgeError, StatusCode};
    use crate::types::Molecule2D;

    type AbiFn = unsafe extern "C" fn() -> u32;
    type VersionFn = unsafe extern "C" fn() -> *const c_char;
    type InfoFn = unsafe extern "C" fn(*mut *mut c_char, *mut *mut c_char) -> i32;
    type JsonFn = unsafe extern "C" fn(*const c_char, *mut *mut c_char, *mut *mut c_char) -> i32;
    type CoordsFn =
        unsafe extern "C" fn(*const c_char, *mut *mut u8, *mut usize, *mut *mut c_char) -> i32;
    type EmbedConformersFn = unsafe extern "C" fn(
        *const c_char,
        c_int,
        c_int,
        c_int,
        *mut *mut c_char,
        *mut *mut c_char,
    ) -> i32;
    type FreeStrFn = unsafe extern "C" fn(*mut c_char);
    type FreeBufFn = unsafe extern "C" fn(*mut u8);

    /// Platform file name: `libchem_rdkit.dylib`, `libchem_rdkit.so` or `chem_rdkit.dll`.
    pub fn library_file_name() -> String {
        libloading::library_filename("chem_rdkit")
            .to_string_lossy()
            .into_owned()
    }

    /// Candidate locations, in search order:
    /// 1. `$BONDSMITH_RDKIT_LIB` (a file, or a directory containing the library);
    /// 2. next to the canonicalized executable: `<exe dir>/`, `<exe dir>/lib/`,
    ///    `<exe dir>/../Frameworks/` (macOS `.app`), `<exe dir>/../lib/` (Linux `$ORIGIN/../lib`),
    ///    `<exe dir>/Frameworks/`, `<exe dir>/../Resources/` (lower-priority macOS fallback);
    /// 3. Linux AppImage: `$APPDIR/usr/lib/libchem_rdkit.so`;
    /// 4. debug builds only: the in-repo dev build `native/rdkit-bridge/build/dist/lib/`.
    pub fn candidate_paths() -> Vec<PathBuf> {
        candidate_entries()
            .into_iter()
            .map(|(path, _)| path)
            .collect()
    }

    fn candidate_entries() -> Vec<(PathBuf, bool)> {
        let name = library_file_name();
        let mut out = Vec::new();
        if let Some(v) = std::env::var_os(LIB_ENV_VAR).filter(|v| !v.is_empty()) {
            let p = PathBuf::from(v);
            if p.is_dir() {
                out.push((p.join(&name), true));
            } else {
                out.push((p, true));
            }
        }
        if let Some(dir) = std::env::current_exe()
            .ok()
            .map(|e| e.canonicalize().unwrap_or(e))
            .and_then(|e| e.parent().map(Path::to_path_buf))
        {
            out.push((dir.join(&name), false));
            out.push((dir.join("lib").join(&name), false));
            out.push((dir.join("..").join("Frameworks").join(&name), false));
            out.push((dir.join("..").join("lib").join(&name), false));
            out.push((dir.join("Frameworks").join(&name), false));
            out.push((dir.join("..").join("Resources").join(&name), false));
        }
        if cfg!(target_os = "linux")
            && let Some(appdir) = std::env::var_os("APPDIR").filter(|v| !v.is_empty())
        {
            out.push((
                PathBuf::from(appdir).join("usr").join("lib").join(&name),
                false,
            ));
        }
        if cfg!(debug_assertions) {
            out.push((
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../native/rdkit-bridge/build/dist/lib")
                    .join(&name),
                false,
            ));
        }
        out
    }

    /// A loaded `libchem_rdkit` with all entry points resolved.
    pub struct RdkitBridge {
        path: PathBuf,
        rdkit_version: String,
        abi_version: u32,
        build_info: InfoFn,
        from_smiles: JsonFn,
        clean_2d: JsonFn,
        props_from_molblock: JsonFn,
        smiles_coords: CoordsFn,
        embed_conformers_json: Option<EmbedConformersFn>,
        free_string: FreeStrFn,
        free_buffer: FreeBufFn,
        // Must be declared last so it is dropped after nothing else can use the pointers.
        _lib: Library,
    }

    impl std::fmt::Debug for RdkitBridge {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("RdkitBridge")
                .field("path", &self.path)
                .field("rdkit_version", &self.rdkit_version)
                .field("abi_version", &self.abi_version)
                .field("has_etkdg_conformers", &self.embed_conformers_json.is_some())
                .finish_non_exhaustive()
        }
    }

    /// # Safety
    ///
    /// `T` must match the exact `extern "C"` function pointer signature exported as `name`
    /// in `chem_bridge.h`, and the returned pointer must never be invoked after `lib` is dropped.
    unsafe fn sym<T: Copy>(lib: &Library, path: &Path, name: &'static str) -> Result<T, BridgeError> {
        let cname = format!("{name}\0");
        // SAFETY: caller upholds that `T` matches the exact C ABI signature of `name`
        // and that the copied function pointer does not outlive `lib`.
        unsafe { lib.get::<T>(cname.as_bytes()) }
            .map(|s| *s)
            .map_err(|source| BridgeError::Symbol {
                name,
                path: path.to_path_buf(),
                source,
            })
    }

    /// # Safety
    ///
    /// `T` must match the exact `extern "C"` function pointer signature exported as `name`
    /// in `chem_bridge.h`, and any returned pointer must never be invoked after `lib` is dropped.
    unsafe fn opt_sym<T: Copy>(lib: &Library, name: &'static str) -> Option<T> {
        let cname = format!("{name}\0");
        // SAFETY: caller upholds that `T` matches the exact C ABI signature of `name`
        // and that the copied function pointer does not outlive `lib`.
        unsafe { lib.get::<T>(cname.as_bytes()) }.ok().map(|s| *s)
    }

    /// Validates a shared library path before invoking `dlopen` (`Library::new`).
    ///
    /// Rejects relative paths, symlinks, non-regular files, files/parents not owned by a
    /// trusted UID, world-writable library files, and world-writable parent directories (such as
    /// `/tmp`). External `$BONDSMITH_RDKIT_LIB` overrides enforce strict `0o022` + `euid/0`
    /// ownership; bundle-relative candidates inside `<exe_dir>/../Frameworks` or
    /// `<exe_dir>/../Resources` also trust the executable's owner UID and tolerate non-world-writable
    /// group-write (`0o020`).
    pub(crate) fn validate_library_path_with_policy(
        path: &Path,
        #[cfg_attr(not(unix), allow(unused_variables))] allow_bundle_relaxation: bool,
    ) -> Result<PathBuf, BridgeError> {
        if path.as_os_str().is_empty() || !path.is_absolute() {
            return Err(BridgeError::InvalidInput(format!(
                "refusing to load shared library from non-absolute path `{}`",
                path.display()
            )));
        }
        let meta = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Still reject a world-writable existing parent directory before returning.
                #[cfg(unix)]
                if let Some(parent) = path.parent()
                    && let Ok(pmeta) = std::fs::symlink_metadata(parent)
                {
                    use std::os::unix::fs::MetadataExt as _;
                    if (pmeta.mode() & 0o002) != 0 {
                        return Err(BridgeError::InvalidInput(format!(
                            "refusing to load shared library from world-writable directory `{}`",
                            parent.display()
                        )));
                    }
                }
                return Ok(path.to_path_buf());
            }
            Err(e) => {
                return Err(BridgeError::InvalidInput(format!(
                    "cannot inspect shared library `{}`: {e}",
                    path.display()
                )));
            }
        };
        if meta.file_type().is_symlink() {
            return Err(BridgeError::InvalidInput(format!(
                "refusing to load symlinked shared library `{}`",
                path.display()
            )));
        }
        if !meta.file_type().is_file() {
            return Err(BridgeError::InvalidInput(format!(
                "refusing to load non-regular shared library `{}`",
                path.display()
            )));
        }
        #[cfg(unix)]
        check_unix_library_ownership_and_mode(path, &meta, allow_bundle_relaxation)?;

        let canonical = std::fs::canonicalize(path).map_err(|e| {
            BridgeError::InvalidInput(format!(
                "cannot canonicalize shared library `{}`: {e}",
                path.display()
            ))
        })?;
        let canon_meta = std::fs::symlink_metadata(&canonical).map_err(|e| {
            BridgeError::InvalidInput(format!(
                "cannot inspect canonical shared library `{}`: {e}",
                canonical.display()
            ))
        })?;
        if canon_meta.file_type().is_symlink() || !canon_meta.file_type().is_file() {
            return Err(BridgeError::InvalidInput(format!(
                "canonical shared library `{}` is not a regular file",
                canonical.display()
            )));
        }
        #[cfg(unix)]
        check_unix_library_ownership_and_mode(&canonical, &canon_meta, allow_bundle_relaxation)?;
        Ok(canonical)
    }

    #[cfg(unix)]
    fn bundle_owner_uid_for_exe(path: &Path, exe: &Path, euid: u32) -> Option<u32> {
        use std::os::unix::fs::MetadataExt as _;

        let exe_canon = std::fs::canonicalize(exe).ok()?;
        let exe_meta = std::fs::metadata(&exe_canon).ok()?;
        let exe_uid = exe_meta.uid();
        let exe_dir = exe_canon.parent()?;
        let contents_dir = exe_dir.parent()?;
        let contents_meta = std::fs::metadata(contents_dir).ok()?;
        if (contents_meta.mode() & 0o002) != 0 {
            return None;
        }
        let cuid = contents_meta.uid();
        if cuid != exe_uid && cuid != euid && cuid != 0 {
            return None;
        }
        let parent = path.parent()?;
        let parent_canon = std::fs::canonicalize(parent).ok()?;
        for subdir in ["Frameworks", "Resources"] {
            let bundle_sub = contents_dir.join(subdir);
            let Ok(sub_sym) = std::fs::symlink_metadata(&bundle_sub) else {
                continue;
            };
            if sub_sym.file_type().is_symlink() {
                continue;
            }
            if let Ok(bundle_sub_canon) = std::fs::canonicalize(&bundle_sub)
                && parent_canon == bundle_sub_canon
            {
                return Some(exe_uid);
            }
        }
        None
    }

    #[cfg(unix)]
    fn check_unix_library_ownership_and_mode(
        path: &Path,
        meta: &std::fs::Metadata,
        allow_bundle_relaxation: bool,
    ) -> Result<(), BridgeError> {
        // SAFETY: `geteuid` is an always-safe POSIX syscall with no preconditions.
        let euid = unsafe { libc::geteuid() };
        let bundle_owner_uid = if allow_bundle_relaxation {
            std::env::current_exe()
                .ok()
                .and_then(|exe| bundle_owner_uid_for_exe(path, &exe, euid))
        } else {
            None
        };
        check_unix_mode_and_uid(path, meta, euid, bundle_owner_uid)
    }

    #[cfg(unix)]
    pub(crate) fn check_unix_mode_and_uid(
        path: &Path,
        meta: &std::fs::Metadata,
        euid: u32,
        bundle_owner_uid: Option<u32>,
    ) -> Result<(), BridgeError> {
        use std::os::unix::fs::MetadataExt as _;

        let is_trusted_uid = |uid: u32| uid == euid || uid == 0 || bundle_owner_uid == Some(uid);
        let uid = meta.uid();
        if !is_trusted_uid(uid) {
            return Err(BridgeError::InvalidInput(format!(
                "refusing to load shared library `{}` owned by untrusted uid {uid}",
                path.display()
            )));
        }
        let mode = meta.mode();
        if (mode & 0o002) != 0 {
            return Err(BridgeError::InvalidInput(format!(
                "refusing to load world-writable shared library `{}` (mode {:04o})",
                path.display(),
                mode & 0o7777
            )));
        }
        if bundle_owner_uid.is_none() && (mode & 0o020) != 0 {
            return Err(BridgeError::InvalidInput(format!(
                "refusing to load group/world-writable shared library `{}` (mode {:04o})",
                path.display(),
                mode & 0o7777
            )));
        }
        if let Some(parent) = path.parent() {
            let pmeta = std::fs::metadata(parent).map_err(|e| {
                BridgeError::InvalidInput(format!(
                    "cannot inspect parent directory of `{}`: {e}",
                    path.display()
                ))
            })?;
            let puid = pmeta.uid();
            if !is_trusted_uid(puid) {
                return Err(BridgeError::InvalidInput(format!(
                    "refusing to load shared library `{}` from directory owned by untrusted uid {puid}",
                    path.display()
                )));
            }
            let pmode = pmeta.mode();
            if (pmode & 0o002) != 0 {
                return Err(BridgeError::InvalidInput(format!(
                    "refusing to load shared library `{}` from world-writable directory `{}` (mode {:04o})",
                    path.display(),
                    parent.display(),
                    pmode & 0o7777
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn discover_from_entries<T, F>(
        entries: Vec<(PathBuf, bool)>,
        mut loader: F,
    ) -> Result<T, BridgeError>
    where
        F: FnMut(&Path, bool) -> Result<T, BridgeError>,
    {
        let mut failures: Vec<String> = Vec::new();
        for (path, is_env_override) in &entries {
            if std::fs::symlink_metadata(path).is_err() {
                continue;
            }
            match loader(path, !is_env_override) {
                Ok(loaded) => return Ok(loaded),
                Err(err) => {
                    // An explicit existing `$BONDSMITH_RDKIT_LIB` override must not silently
                    // fall back to an unrelated library when it fails validation or dlopen.
                    if *is_env_override {
                        return Err(err);
                    }
                    failures.push(format!("{}: {err}", path.display()));
                }
            }
        }
        if failures.is_empty() {
            Err(BridgeError::LibraryNotFound {
                searched: entries.into_iter().map(|(p, _)| p).collect(),
            })
        } else {
            Err(BridgeError::Unavailable(format!(
                "all existing libchem_rdkit candidates failed to load: {}",
                failures.join("; ")
            )))
        }
    }

    impl RdkitBridge {
        /// Searches all existing [`candidate_paths`] and loads the first library that succeeds.
        /// Collects per-path error reasons if every existing candidate fails to load.
        pub fn discover() -> Result<Self, BridgeError> {
            discover_from_entries(candidate_entries(), |path, allow_bundle_relaxation| {
                Self::load_with_policy(path, allow_bundle_relaxation)
            })
        }

        /// Loads the library at `path` and verifies its ABI revision.
        pub fn load(path: impl AsRef<Path>) -> Result<Self, BridgeError> {
            Self::load_with_policy(path.as_ref(), true)
        }

        fn load_with_policy(
            path: &Path,
            allow_bundle_relaxation: bool,
        ) -> Result<Self, BridgeError> {
            let path = validate_library_path_with_policy(path, allow_bundle_relaxation)?;
            // SAFETY: loading runs the library's static initialisers. libchem_rdkit's are
            // RDKit's own (periodic table, loggers) and have no preconditions.
            let lib = unsafe { Library::new(&path) }.map_err(|source| BridgeError::Load {
                path: path.clone(),
                source,
            })?;
            // SAFETY: `AbiFn` matches `chem_bridge_abi_version` in chem_bridge.h; `lib` stays alive.
            let abi: AbiFn = unsafe { sym(&lib, &path, "chem_bridge_abi_version") }?;
            // SAFETY: no arguments, returns a plain integer.
            let abi_version = unsafe { abi() };
            if abi_version != EXPECTED_ABI_VERSION {
                return Err(BridgeError::AbiMismatch {
                    expected: EXPECTED_ABI_VERSION,
                    found: abi_version,
                });
            }
            // SAFETY: `VersionFn` matches `chem_bridge_rdkit_version` in chem_bridge.h.
            let version: VersionFn = unsafe { sym(&lib, &path, "chem_bridge_rdkit_version") }?;
            // SAFETY: returns a static NUL-terminated string owned by the library (or NULL on broken libs).
            let version_ptr = unsafe { version() };
            if version_ptr.is_null() {
                return Err(BridgeError::Native {
                    code: StatusCode::Internal,
                    message: "chem_bridge_rdkit_version returned NULL".to_owned(),
                });
            }
            let rdkit_version = unsafe { CStr::from_ptr(version_ptr) }
                .to_string_lossy()
                .into_owned();
            // SAFETY: each symbol type alias matches the exact C ABI declaration in chem_bridge.h
            // (verified for ABI 1 above), and `_lib` is stored last in `Self` so it outlives all
            // copied function pointers.
            unsafe {
                Ok(Self {
                    rdkit_version,
                    abi_version,
                    build_info: sym(&lib, &path, "chem_bridge_build_info_json")?,
                    from_smiles: sym(&lib, &path, "chem_bridge_from_smiles_json")?,
                    clean_2d: sym(&lib, &path, "chem_bridge_clean_2d_molblock")?,
                    props_from_molblock: sym(
                        &lib,
                        &path,
                        "chem_bridge_mol_properties_from_molblock",
                    )?,
                    smiles_coords: sym(&lib, &path, "chem_bridge_smiles_coords_f32")?,
                    embed_conformers_json: opt_sym(&lib, "chem_bridge_embed_conformers_json"),
                    free_string: sym(&lib, &path, "chem_bridge_free_string")?,
                    free_buffer: sym(&lib, &path, "chem_bridge_free_buffer")?,
                    path,
                    _lib: lib,
                })
            }
        }

        /// Whether the loaded `libchem_rdkit` exports the optional ETKDGv3 conformer
        /// embedding symbol (`chem_bridge_embed_conformers_json`).
        pub fn has_etkdg_conformers(&self) -> bool {
            self.embed_conformers_json.is_some()
        }

        /// Path the library was loaded from.
        pub fn path(&self) -> &Path {
            &self.path
        }

        /// RDKit version compiled into the library, e.g. `"2026.03.6"`.
        pub fn rdkit_version(&self) -> &str {
            &self.rdkit_version
        }

        /// C ABI revision reported by the library.
        pub fn abi_version(&self) -> u32 {
            self.abi_version
        }

        /// Takes ownership of a library-allocated string and frees it with the library.
        fn take_string(&self, p: *mut c_char) -> Option<String> {
            if p.is_null() {
                return None;
            }
            // SAFETY: `p` is a NUL-terminated string allocated by libchem_rdkit and not yet
            // freed; it is freed exactly once, by the library's own allocator.
            let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
            unsafe { (self.free_string)(p) };
            Some(s)
        }

        fn finish(
            &self,
            status: i32,
            out: *mut c_char,
            err: *mut c_char,
        ) -> Result<String, BridgeError> {
            let out = self.take_string(out);
            let err = self.take_string(err);
            if status != 0 {
                return Err(BridgeError::Native {
                    code: StatusCode::from_raw(status),
                    message: err.unwrap_or_else(|| "no message".to_owned()),
                });
            }
            out.ok_or_else(|| BridgeError::Native {
                code: StatusCode::Internal,
                message: "OK status without payload".to_owned(),
            })
        }

        fn call_json(&self, f: JsonFn, input: &str) -> Result<String, BridgeError> {
            let c = CString::new(input).map_err(|_| {
                BridgeError::InvalidInput("input contains an interior NUL byte".into())
            })?;
            let mut out: *mut c_char = std::ptr::null_mut();
            let mut err: *mut c_char = std::ptr::null_mut();
            // SAFETY: `c` is a valid NUL-terminated string for the duration of the call and
            // both out-pointers point at writable locals.
            let status = unsafe { f(c.as_ptr(), &mut out, &mut err) };
            self.finish(status, out, err)
        }

        /// Component versions compiled into the library (RDKit, CoordGen, maeparser, InChI, Boost).
        pub fn build_info(&self) -> Result<serde_json::Value, BridgeError> {
            let mut out: *mut c_char = std::ptr::null_mut();
            let mut err: *mut c_char = std::ptr::null_mut();
            // SAFETY: both out-pointers point at writable locals.
            let status = unsafe { (self.build_info)(&mut out, &mut err) };
            Ok(serde_json::from_str(&self.finish(status, out, err)?)?)
        }

        /// Raw JSON for [`Self::from_smiles`].
        pub fn from_smiles_json(&self, smiles: &str) -> Result<String, BridgeError> {
            self.call_json(self.from_smiles, smiles)
        }

        /// SMILES -> CoordGen 2D + CIP + wedges + canonical SMILES + InChI/InChIKey.
        pub fn from_smiles(&self, smiles: &str) -> Result<Molecule2D, BridgeError> {
            Ok(serde_json::from_str(&self.from_smiles_json(smiles)?)?)
        }

        /// V2000/V3000 molblock -> CoordGen 2D clean-up (atom order preserved).
        pub fn clean_2d_molblock(&self, molblock: &str) -> Result<Molecule2D, BridgeError> {
            Ok(serde_json::from_str(
                &self.call_json(self.clean_2d, molblock)?,
            )?)
        }

        /// V2000/V3000 molblock -> identifiers and CIP labels, keeping the input geometry.
        pub fn properties_from_molblock(&self, molblock: &str) -> Result<Molecule2D, BridgeError> {
            Ok(serde_json::from_str(
                &self.call_json(self.props_from_molblock, molblock)?,
            )?)
        }

        /// SMILES -> CoordGen coordinates only (`[x, y]` per atom, SMILES atom order).
        pub fn smiles_coords(&self, smiles: &str) -> Result<Vec<[f32; 2]>, BridgeError> {
            let c = CString::new(smiles).map_err(|_| {
                BridgeError::InvalidInput("input contains an interior NUL byte".into())
            })?;
            let mut buf: *mut u8 = std::ptr::null_mut();
            let mut len: usize = 0;
            let mut err: *mut c_char = std::ptr::null_mut();
            // SAFETY: valid C string and writable out-pointers.
            let status = unsafe { (self.smiles_coords)(c.as_ptr(), &mut buf, &mut len, &mut err) };
            let err = self.take_string(err);
            if status != 0 {
                if !buf.is_null() {
                    // SAFETY: library-allocated buffer, freed once by the library.
                    unsafe { (self.free_buffer)(buf) };
                }
                return Err(BridgeError::Native {
                    code: StatusCode::from_raw(status),
                    message: err.unwrap_or_default(),
                });
            }
            // SAFETY: `buf` is library-allocated (or null) and `self.free_buffer` releases it once.
            unsafe {
                super::decode_and_free_coords_buffer(buf, len, |p| (self.free_buffer)(p))
            }
        }

        /// SMILES -> RDKit ETKDGv3 multi-conformer ensemble + MMFF94s/UFF optimization as JSON.
        ///
        /// Returns `Ok(None)` when the loaded `libchem_rdkit` binary lacks the additive
        /// `chem_bridge_embed_conformers_json` symbol so callers can fall back cleanly.
        pub fn embed_conformers_etkdg(
            &self,
            smiles: &str,
            max_confs: usize,
            seed: u32,
            use_mmff94s: bool,
        ) -> Result<Option<String>, BridgeError> {
            let Some(f) = self.embed_conformers_json else {
                return Ok(None);
            };
            if max_confs == 0 {
                return Err(BridgeError::InvalidInput(
                    "max_confs must be at least 1".into(),
                ));
            }
            let c = CString::new(smiles).map_err(|_| {
                BridgeError::InvalidInput("input contains an interior NUL byte".into())
            })?;
            let max_c = c_int::try_from(max_confs).unwrap_or(c_int::MAX);
            let seed_c = super::normalize_etkdg_seed(seed);
            let mmff94s_c = c_int::from(use_mmff94s);
            let mut out: *mut c_char = std::ptr::null_mut();
            let mut err: *mut c_char = std::ptr::null_mut();
            // SAFETY: `c` is a valid NUL-terminated C string for the duration of the call,
            // and both `out` and `err` point to writable local pointers.
            let status = unsafe { f(c.as_ptr(), max_c, seed_c, mmff94s_c, &mut out, &mut err) };
            Ok(Some(self.finish(status, out, err)?))
        }
    }
}

#[cfg(any(target_os = "ios", target_arch = "wasm32"))]
mod ios {
    use std::path::{Path, PathBuf};

    use crate::error::BridgeError;
    use crate::types::Molecule2D;

    #[cfg(bondsmith_ios_static_rdkit)]
    use std::ffi::{CStr, CString, c_char};
    #[cfg(bondsmith_ios_static_etkdg)]
    use std::ffi::c_int;

    #[cfg(bondsmith_ios_static_rdkit)]
    use super::EXPECTED_ABI_VERSION;
    #[cfg(bondsmith_ios_static_rdkit)]
    use crate::error::StatusCode;

    #[cfg(bondsmith_ios_static_rdkit)]
    type JsonFn = unsafe extern "C" fn(*const c_char, *mut *mut c_char, *mut *mut c_char) -> i32;

    #[cfg(bondsmith_ios_static_rdkit)]
    unsafe extern "C" {
        fn chem_bridge_abi_version() -> u32;
        fn chem_bridge_rdkit_version() -> *const c_char;
        fn chem_bridge_build_info_json(
            out_json: *mut *mut c_char,
            out_err: *mut *mut c_char,
        ) -> i32;
        fn chem_bridge_from_smiles_json(
            smiles: *const c_char,
            out_json: *mut *mut c_char,
            out_err: *mut *mut c_char,
        ) -> i32;
        fn chem_bridge_clean_2d_molblock(
            molblock: *const c_char,
            out_json: *mut *mut c_char,
            out_err: *mut *mut c_char,
        ) -> i32;
        fn chem_bridge_mol_properties_from_molblock(
            molblock: *const c_char,
            out_json: *mut *mut c_char,
            out_err: *mut *mut c_char,
        ) -> i32;
        fn chem_bridge_smiles_coords_f32(
            smiles: *const c_char,
            out_buf: *mut *mut u8,
            out_len: *mut usize,
            out_err: *mut *mut c_char,
        ) -> i32;
        #[cfg(bondsmith_ios_static_etkdg)]
        fn chem_bridge_embed_conformers_json(
            smiles: *const c_char,
            max_confs: c_int,
            random_seed: c_int,
            use_mmff94s: c_int,
            out_json: *mut *mut c_char,
            out_err: *mut *mut c_char,
        ) -> i32;
        fn chem_bridge_free_string(ptr: *mut c_char);
        fn chem_bridge_free_buffer(ptr: *mut u8);
    }

    #[cfg(all(not(bondsmith_ios_static_rdkit), not(target_arch = "wasm32")))]
    const UNAVAILABLE_MSG: &str = "ChemRdkit.xcframework not linked in this iOS build";
    #[cfg(all(not(bondsmith_ios_static_rdkit), target_arch = "wasm32"))]
    const UNAVAILABLE_MSG: &str = "RDKit is not included in the browser version";

    /// Platform archive name on iOS (`libchem_rdkit.a` inside `ChemRdkit.xcframework`).
    pub fn library_file_name() -> String {
        "libchem_rdkit.a".to_owned()
    }

    /// iOS uses static linking (`ChemRdkit.xcframework`) rather than runtime dynamic discovery.
    pub fn candidate_paths() -> Vec<PathBuf> {
        Vec::new()
    }

    /// Statically linked `libchem_rdkit` bridge on iOS.
    pub struct RdkitBridge {
        path: PathBuf,
        rdkit_version: String,
        abi_version: u32,
    }

    impl std::fmt::Debug for RdkitBridge {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("RdkitBridge")
                .field("path", &self.path)
                .field("rdkit_version", &self.rdkit_version)
                .field("abi_version", &self.abi_version)
                .field("has_etkdg_conformers", &self.has_etkdg_conformers())
                .finish_non_exhaustive()
        }
    }

    impl RdkitBridge {
        /// Initializes the statically linked iOS bridge and verifies its ABI revision.
        pub fn discover() -> Result<Self, BridgeError> {
            Self::load("static://libchem_rdkit.a")
        }

        /// Initializes the statically linked iOS bridge (ignoring dynamic paths) and verifies its
        /// ABI revision.
        pub fn load(path: impl AsRef<Path>) -> Result<Self, BridgeError> {
            #[cfg(bondsmith_ios_static_rdkit)]
            {
                // SAFETY: no arguments, returns a plain integer.
                let abi_version = unsafe { chem_bridge_abi_version() };
                if abi_version != EXPECTED_ABI_VERSION {
                    return Err(BridgeError::AbiMismatch {
                        expected: EXPECTED_ABI_VERSION,
                        found: abi_version,
                    });
                }
                // SAFETY: returns a static NUL-terminated string owned by the library (or NULL on broken libs).
                let version_ptr = unsafe { chem_bridge_rdkit_version() };
                if version_ptr.is_null() {
                    return Err(BridgeError::Native {
                        code: StatusCode::Internal,
                        message: "chem_bridge_rdkit_version returned NULL".to_owned(),
                    });
                }
                let rdkit_version = unsafe { CStr::from_ptr(version_ptr) }
                    .to_string_lossy()
                    .into_owned();
                let resolved_path = if path.as_ref().as_os_str().is_empty() {
                    PathBuf::from("static://libchem_rdkit.a")
                } else {
                    path.as_ref().to_path_buf()
                };
                Ok(Self {
                    path: resolved_path,
                    rdkit_version,
                    abi_version,
                })
            }
            #[cfg(not(bondsmith_ios_static_rdkit))]
            {
                let _ = path;
                Err(BridgeError::Unavailable(UNAVAILABLE_MSG.to_owned()))
            }
        }

        /// Logical path of the static library.
        pub fn path(&self) -> &Path {
            &self.path
        }

        /// RDKit version compiled into the library, e.g. `"2026.03.6"`.
        pub fn rdkit_version(&self) -> &str {
            &self.rdkit_version
        }

        /// C ABI revision reported by the library.
        pub fn abi_version(&self) -> u32 {
            self.abi_version
        }

        /// Whether the statically linked library exposes `chem_bridge_embed_conformers_json`.
        pub fn has_etkdg_conformers(&self) -> bool {
            cfg!(bondsmith_ios_static_etkdg)
        }

        /// SMILES -> RDKit ETKDGv3 multi-conformer ensemble + MMFF94s/UFF optimization as JSON.
        ///
        /// Calls the statically linked `chem_bridge_embed_conformers_json` symbol when present
        /// in `ChemRdkit.xcframework` (`bondsmith_ios_static_etkdg`), or returns `Ok(None)` on
        /// older static archives / WASM builds so callers fall back cleanly.
        pub fn embed_conformers_etkdg(
            &self,
            smiles: &str,
            max_confs: usize,
            seed: u32,
            use_mmff94s: bool,
        ) -> Result<Option<String>, BridgeError> {
            if max_confs == 0 {
                return Err(BridgeError::InvalidInput(
                    "max_confs must be at least 1".into(),
                ));
            }
            #[cfg(bondsmith_ios_static_etkdg)]
            {
                let c = CString::new(smiles).map_err(|_| {
                    BridgeError::InvalidInput("input contains an interior NUL byte".into())
                })?;
                let max_c = c_int::try_from(max_confs).unwrap_or(c_int::MAX);
                let seed_c = super::normalize_etkdg_seed(seed);
                let mmff94s_c = c_int::from(use_mmff94s);
                let mut out: *mut c_char = std::ptr::null_mut();
                let mut err: *mut c_char = std::ptr::null_mut();
                // SAFETY: `c` is a valid NUL-terminated C string for the duration of the call,
                // and both `out` and `err` point to writable local pointers.
                let status = unsafe {
                    chem_bridge_embed_conformers_json(
                        c.as_ptr(),
                        max_c,
                        seed_c,
                        mmff94s_c,
                        &mut out,
                        &mut err,
                    )
                };
                Ok(Some(Self::finish(status, out, err)?))
            }
            #[cfg(not(bondsmith_ios_static_etkdg))]
            {
                let _ = (smiles, seed, use_mmff94s);
                Ok(None)
            }
        }

        #[cfg(bondsmith_ios_static_rdkit)]
        fn take_string(p: *mut c_char) -> Option<String> {
            if p.is_null() {
                return None;
            }
            // SAFETY: `p` is a NUL-terminated string allocated by libchem_rdkit and freed once.
            let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
            unsafe { chem_bridge_free_string(p) };
            Some(s)
        }

        #[cfg(bondsmith_ios_static_rdkit)]
        fn finish(
            status: i32,
            out: *mut c_char,
            err: *mut c_char,
        ) -> Result<String, BridgeError> {
            let out = Self::take_string(out);
            let err = Self::take_string(err);
            if status != 0 {
                return Err(BridgeError::Native {
                    code: StatusCode::from_raw(status),
                    message: err.unwrap_or_else(|| "no message".to_owned()),
                });
            }
            out.ok_or_else(|| BridgeError::Native {
                code: StatusCode::Internal,
                message: "OK status without payload".to_owned(),
            })
        }

        #[cfg(bondsmith_ios_static_rdkit)]
        fn call_json(f: JsonFn, input: &str) -> Result<String, BridgeError> {
            let c = CString::new(input).map_err(|_| {
                BridgeError::InvalidInput("input contains an interior NUL byte".into())
            })?;
            let mut out: *mut c_char = std::ptr::null_mut();
            let mut err: *mut c_char = std::ptr::null_mut();
            // SAFETY: `c` is a valid NUL-terminated string and out-pointers point at locals.
            let status = unsafe { f(c.as_ptr(), &mut out, &mut err) };
            Self::finish(status, out, err)
        }

        /// Component versions compiled into the library (RDKit, CoordGen, maeparser, InChI, Boost).
        pub fn build_info(&self) -> Result<serde_json::Value, BridgeError> {
            #[cfg(bondsmith_ios_static_rdkit)]
            {
                let mut out: *mut c_char = std::ptr::null_mut();
                let mut err: *mut c_char = std::ptr::null_mut();
                // SAFETY: both out-pointers point at writable locals.
                let status = unsafe { chem_bridge_build_info_json(&mut out, &mut err) };
                Ok(serde_json::from_str(&Self::finish(status, out, err)?)?)
            }
            #[cfg(not(bondsmith_ios_static_rdkit))]
            {
                Err(BridgeError::Unavailable(UNAVAILABLE_MSG.to_owned()))
            }
        }

        /// Raw JSON for [`Self::from_smiles`].
        pub fn from_smiles_json(&self, smiles: &str) -> Result<String, BridgeError> {
            #[cfg(bondsmith_ios_static_rdkit)]
            {
                Self::call_json(chem_bridge_from_smiles_json, smiles)
            }
            #[cfg(not(bondsmith_ios_static_rdkit))]
            {
                let _ = smiles;
                Err(BridgeError::Unavailable(UNAVAILABLE_MSG.to_owned()))
            }
        }

        /// SMILES -> CoordGen 2D + CIP + wedges + canonical SMILES + InChI/InChIKey.
        pub fn from_smiles(&self, smiles: &str) -> Result<Molecule2D, BridgeError> {
            Ok(serde_json::from_str(&self.from_smiles_json(smiles)?)?)
        }

        /// V2000/V3000 molblock -> CoordGen 2D clean-up (atom order preserved).
        pub fn clean_2d_molblock(&self, molblock: &str) -> Result<Molecule2D, BridgeError> {
            #[cfg(bondsmith_ios_static_rdkit)]
            {
                Ok(serde_json::from_str(&Self::call_json(
                    chem_bridge_clean_2d_molblock,
                    molblock,
                )?)?)
            }
            #[cfg(not(bondsmith_ios_static_rdkit))]
            {
                let _ = molblock;
                Err(BridgeError::Unavailable(UNAVAILABLE_MSG.to_owned()))
            }
        }

        /// V2000/V3000 molblock -> identifiers and CIP labels, keeping the input geometry.
        pub fn properties_from_molblock(&self, molblock: &str) -> Result<Molecule2D, BridgeError> {
            #[cfg(bondsmith_ios_static_rdkit)]
            {
                Ok(serde_json::from_str(&Self::call_json(
                    chem_bridge_mol_properties_from_molblock,
                    molblock,
                )?)?)
            }
            #[cfg(not(bondsmith_ios_static_rdkit))]
            {
                let _ = molblock;
                Err(BridgeError::Unavailable(UNAVAILABLE_MSG.to_owned()))
            }
        }

        /// SMILES -> CoordGen coordinates only (`[x, y]` per atom, SMILES atom order).
        pub fn smiles_coords(&self, smiles: &str) -> Result<Vec<[f32; 2]>, BridgeError> {
            #[cfg(bondsmith_ios_static_rdkit)]
            {
                let c = CString::new(smiles).map_err(|_| {
                    BridgeError::InvalidInput("input contains an interior NUL byte".into())
                })?;
                let mut buf: *mut u8 = std::ptr::null_mut();
                let mut len: usize = 0;
                let mut err: *mut c_char = std::ptr::null_mut();
                // SAFETY: valid C string and writable out-pointers.
                let status =
                    unsafe { chem_bridge_smiles_coords_f32(c.as_ptr(), &mut buf, &mut len, &mut err) };
                let err = Self::take_string(err);
                if status != 0 {
                    if !buf.is_null() {
                        // SAFETY: library-allocated buffer, freed once by the library.
                        unsafe { chem_bridge_free_buffer(buf) };
                    }
                    return Err(BridgeError::Native {
                        code: StatusCode::from_raw(status),
                        message: err.unwrap_or_default(),
                    });
                }
                // SAFETY: `buf` is library-allocated (or null) and `chem_bridge_free_buffer` releases it once.
                unsafe {
                    super::decode_and_free_coords_buffer(buf, len, |p| chem_bridge_free_buffer(p))
                }
            }
            #[cfg(not(bondsmith_ios_static_rdkit))]
            {
                let _ = smiles;
                Err(BridgeError::Unavailable(UNAVAILABLE_MSG.to_owned()))
            }
        }
    }
}

#[cfg(not(any(target_os = "ios", target_arch = "wasm32")))]
pub use desktop::{RdkitBridge, candidate_paths, library_file_name};

#[cfg(any(target_os = "ios", target_arch = "wasm32"))]
pub use ios::{RdkitBridge, candidate_paths, library_file_name};

// `RdkitBridge` is Send + Sync automatically (Library/static symbols, fn pointers, owned strings).
// That is sound because chem_bridge.h documents every entry point as safe to call concurrently
// (CoordGen, InChI, CIP labeling, and 3D conformer embedding/dedup are serialized inside the library).

#[cfg(all(test, not(any(target_os = "ios", target_arch = "wasm32"))))]
mod tests {
    use super::*;

    #[test]
    fn dlopen_rejects_relative_symlink_and_world_writable_paths() {
        // 1. Relative path must be rejected before dlopen.
        let rel_err = RdkitBridge::load("libchem_rdkit.dylib").unwrap_err();
        assert!(matches!(rel_err, crate::error::BridgeError::InvalidInput(_)), "{rel_err:?}");

        let base = std::env::temp_dir().join(format!(
            "bondsmith-ffi-sec-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt as _, symlink};
            std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();

            // 2. Symlink must be rejected before dlopen.
            let real_file = base.join("real_dummy.dylib");
            let link_file = base.join("link_dummy.dylib");
            std::fs::write(&real_file, b"not-a-dylib").unwrap();
            std::fs::set_permissions(&real_file, std::fs::Permissions::from_mode(0o600)).unwrap();
            symlink(&real_file, &link_file).unwrap();
            let sym_err = RdkitBridge::load(&link_file).unwrap_err();
            assert!(
                matches!(sym_err, crate::error::BridgeError::InvalidInput(ref m) if m.contains("symlink")),
                "expected symlink rejection, got {sym_err:?}"
            );

            // 3. World-writable file must be rejected before dlopen.
            let ww_file = base.join("world_writable.dylib");
            std::fs::write(&ww_file, b"not-a-dylib").unwrap();
            std::fs::set_permissions(&ww_file, std::fs::Permissions::from_mode(0o666)).unwrap();
            let ww_err = RdkitBridge::load(&ww_file).unwrap_err();
            assert!(
                matches!(ww_err, crate::error::BridgeError::InvalidInput(ref m) if m.contains("writable")),
                "expected writable rejection, got {ww_err:?}"
            );

            // 4. File inside a world-writable parent directory must be rejected before dlopen.
            let ww_dir = base.join("public_dir");
            std::fs::create_dir_all(&ww_dir).unwrap();
            std::fs::set_permissions(&ww_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
            let in_ww = ww_dir.join("clean_file.dylib");
            std::fs::write(&in_ww, b"not-a-dylib").unwrap();
            std::fs::set_permissions(&in_ww, std::fs::Permissions::from_mode(0o600)).unwrap();
            let dir_err = RdkitBridge::load(&in_ww).unwrap_err();
            assert!(
                matches!(dir_err, crate::error::BridgeError::InvalidInput(ref m) if m.contains("world-writable directory")),
                "expected world-writable parent dir rejection, got {dir_err:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn bundle_policy_tolerates_group_write_and_exe_owner_while_external_stays_strict() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let base = std::env::temp_dir().join(format!(
            "bondsmith-ffi-bundle-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let macos_dir = base.join("BondSmith.app/Contents/MacOS");
        let frameworks_dir = base.join("BondSmith.app/Contents/Frameworks");
        let resources_dir = base.join("BondSmith.app/Contents/Resources");
        std::fs::create_dir_all(&macos_dir).unwrap();
        std::fs::create_dir_all(&frameworks_dir).unwrap();
        std::fs::create_dir_all(&resources_dir).unwrap();
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(
            base.join("BondSmith.app/Contents"),
            std::fs::Permissions::from_mode(0o775),
        )
        .unwrap();
        std::fs::set_permissions(&frameworks_dir, std::fs::Permissions::from_mode(0o775)).unwrap();
        std::fs::set_permissions(&resources_dir, std::fs::Permissions::from_mode(0o775)).unwrap();

        let fake_exe = macos_dir.join("BondSmith");
        std::fs::write(&fake_exe, b"exe").unwrap();
        std::fs::set_permissions(&fake_exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let gw_fw_lib = frameworks_dir.join("libchem_rdkit.dylib");
        std::fs::write(&gw_fw_lib, b"not-a-dylib").unwrap();
        std::fs::set_permissions(&gw_fw_lib, std::fs::Permissions::from_mode(0o775)).unwrap();

        let gw_res_lib = resources_dir.join("libchem_rdkit.dylib");
        std::fs::write(&gw_res_lib, b"not-a-dylib").unwrap();
        std::fs::set_permissions(&gw_res_lib, std::fs::Permissions::from_mode(0o775)).unwrap();

        let meta_fw = std::fs::symlink_metadata(&gw_fw_lib).unwrap();
        let owner_uid = meta_fw.uid();
        // Simulate a different non-root euid reading an app bundle owned by `owner_uid`.
        let simulated_euid = owner_uid.wrapping_add(1).max(1);

        // Bundle-relative Frameworks and Resources paths trust the exe owner UID and tolerate 0o020.
        assert!(
            desktop::check_unix_mode_and_uid(&gw_fw_lib, &meta_fw, simulated_euid, Some(owner_uid))
                .is_ok()
        );
        let meta_res = std::fs::symlink_metadata(&gw_res_lib).unwrap();
        assert!(
            desktop::check_unix_mode_and_uid(&gw_res_lib, &meta_res, simulated_euid, Some(owner_uid))
                .is_ok()
        );

        // External override (`bundle_owner_uid = None`) strictly rejects group-write (0o020) and non-euid owner.
        let ext_gw_err =
            desktop::check_unix_mode_and_uid(&gw_fw_lib, &meta_fw, owner_uid, None).unwrap_err();
        assert!(
            matches!(ext_gw_err, crate::error::BridgeError::InvalidInput(ref m) if m.contains("group/world-writable")),
            "expected strict group-write rejection for external override, got {ext_gw_err:?}"
        );
        let ext_uid_err =
            desktop::check_unix_mode_and_uid(&gw_fw_lib, &meta_fw, simulated_euid, None).unwrap_err();
        assert!(
            matches!(ext_uid_err, crate::error::BridgeError::InvalidInput(ref m) if m.contains("untrusted uid")),
            "expected strict uid rejection for external override, got {ext_uid_err:?}"
        );

        // World-writable (0o002) is ALWAYS rejected even inside the bundle.
        std::fs::set_permissions(&gw_fw_lib, std::fs::Permissions::from_mode(0o777)).unwrap();
        let meta_ww = std::fs::symlink_metadata(&gw_fw_lib).unwrap();
        let ww_err =
            desktop::check_unix_mode_and_uid(&gw_fw_lib, &meta_ww, owner_uid, Some(owner_uid))
                .unwrap_err();
        assert!(
            matches!(ww_err, crate::error::BridgeError::InvalidInput(ref m) if m.contains("world-writable")),
            "expected world-writable rejection inside bundle, got {ww_err:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn discover_tries_all_existing_candidates_and_collects_errors() {
        let base = std::env::temp_dir().join(format!(
            "bondsmith-ffi-discover-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let first = base.join("first.so");
        let missing = base.join("missing.so");
        let second = base.join("second.so");
        std::fs::write(&first, b"bad1").unwrap();
        std::fs::write(&second, b"good2").unwrap();

        // Fallback succeeds on the second existing candidate after the first fails.
        let mut tried = Vec::new();
        let ok = desktop::discover_from_entries(
            vec![
                (first.clone(), false),
                (missing.clone(), false),
                (second.clone(), false),
            ],
            |p, allow_bundle| {
                tried.push((p.to_path_buf(), allow_bundle));
                if p == first {
                    Err(crate::error::BridgeError::InvalidInput("first failed".into()))
                } else {
                    Ok(p.to_path_buf())
                }
            },
        )
        .unwrap();
        assert_eq!(ok, second);
        assert_eq!(tried, vec![(first.clone(), true), (second.clone(), true)]);

        // Explicit existing env override fails fast with strict policy (allow_bundle = false)
        // instead of silently falling back to a later candidate.
        let mut env_tried = Vec::new();
        let env_err = desktop::discover_from_entries(
            vec![(first.clone(), true), (second.clone(), false)],
            |p, allow_bundle| {
                env_tried.push((p.to_path_buf(), allow_bundle));
                Err::<std::path::PathBuf, _>(crate::error::BridgeError::InvalidInput("env bad".into()))
            },
        )
        .unwrap_err();
        assert!(env_err.to_string().contains("env bad"));
        assert_eq!(env_tried, vec![(first.clone(), false)]);

        // When every existing candidate fails, all per-path errors are collected.
        let err = desktop::discover_from_entries(
            vec![(first.clone(), false), (second.clone(), false)],
            |p, _| Err::<(), _>(crate::error::BridgeError::InvalidInput(format!("bad {}", p.display()))),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("first.so"), "missing first path in {msg}");
        assert!(msg.contains("second.so"), "missing second path in {msg}");

        // `candidate_paths()` includes the lower-priority `../Resources` fallback.
        let candidates = candidate_paths();
        assert!(
            candidates.iter().any(|p| p
                .parent()
                .and_then(|d| d.file_name())
                .is_some_and(|n| n == "Resources")),
            "expected ../Resources fallback in {candidates:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn decode_smiles_coords_rejects_trailing_oversized_and_non_finite() {
        // Valid 2-atom buffer
        let mut ok_buf = Vec::new();
        for f in [1.0_f32, -2.5_f32, 3.25_f32, 0.0_f32] {
            ok_buf.extend_from_slice(&f.to_le_bytes());
        }
        let coords = decode_smiles_coords_bytes(&ok_buf).unwrap();
        assert_eq!(coords, vec![[1.0, -2.5], [3.25, 0.0]]);

        // Trailing bytes (not multiple of 8)
        let err = decode_smiles_coords_bytes(&[0u8; 10]).unwrap_err();
        assert!(matches!(err, crate::error::BridgeError::Native { .. }), "{err:?}");

        // Non-finite coordinate (NaN)
        let mut nan_buf = Vec::new();
        nan_buf.extend_from_slice(&f32::NAN.to_le_bytes());
        nan_buf.extend_from_slice(&0.0_f32.to_le_bytes());
        let err = decode_smiles_coords_bytes(&nan_buf).unwrap_err();
        assert!(matches!(err, crate::error::BridgeError::Native { .. }), "{err:?}");

        // Oversized buffer
        let huge = vec![0u8; MAX_COORDS_BYTES + 8];
        let err = decode_smiles_coords_bytes(&huge).unwrap_err();
        assert!(matches!(err, crate::error::BridgeError::Native { .. }), "{err:?}");
    }

    #[test]
    fn decode_and_free_coords_buffer_rejects_oversized_before_slice_and_frees() {
        let mut dummy: u8 = 0;
        let ptr: *mut u8 = &mut dummy;

        // `usize::MAX` would immediately trigger UB/panic in `from_raw_parts` if not
        // rejected before forming the slice, and `free_buf` must still run exactly once.
        for bad_len in [MAX_COORDS_BYTES + 1, usize::MAX] {
            let mut freed_ptr: Option<*mut u8> = None;
            let err = unsafe {
                decode_and_free_coords_buffer(ptr, bad_len, |p| {
                    assert!(freed_ptr.is_none(), "free_buf called more than once");
                    freed_ptr = Some(p);
                })
            }
            .unwrap_err();
            assert!(
                matches!(
                    err,
                    crate::error::BridgeError::Native {
                        code: crate::error::StatusCode::Internal,
                        ..
                    }
                ),
                "expected Internal error for len={bad_len}, got {err:?}"
            );
            assert_eq!(freed_ptr, Some(ptr), "non-null buffer must be freed");
        }
    }
}

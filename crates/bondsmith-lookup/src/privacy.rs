use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::{Host, Url};

use crate::error::LookupError;

/// Environment variable that hard-locks `bondsmith-lookup` into `StrictOffline` mode.
pub const BONDSMITH_ZERO_EGRESS_ENV: &str = "BONDSMITH_ZERO_EGRESS";

/// Hardcoded HTTPS federated lookup host allowlist.
pub const FEDERATED_HTTPS_ALLOWLIST: &[&str] = &[
    "pubchem.ncbi.nlm.nih.gov",
    "www.ebi.ac.uk",
    "api.openalex.org",
    "chemrxiv.org",
];

/// Privacy and network egress mode for `bondsmith-lookup`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LookupPrivacyMode {
    /// Default air-gapped mode: zero HTTP client instantiation, all federated calls hard-blocked.
    #[default]
    StrictOffline,
    /// Opt-in privacy-preserving hybrid: 4-char InChIKey k-anonymity prefix & blurred reaction center only.
    KAnonymityAndBlurred,
    /// Explicit opt-in open-allowlist federated mode (PubChem, EMBL-EBI ChEMBL, OpenAlex).
    FederatedOpenAllowlist,
}

/// Resolve the active [`LookupPrivacyMode`] using `BONDSMITH_ZERO_EGRESS` and the user's air-gap setting.
///
/// Whenever `BONDSMITH_ZERO_EGRESS=1` (or `true`/`yes`) OR `user_air_gap == true`,
/// this strictly forces [`LookupPrivacyMode::StrictOffline`].
pub fn resolve_privacy_mode(
    user_air_gap: bool,
    opt_in_hybrid: bool,
) -> LookupPrivacyMode {
    let env_val = std::env::var(BONDSMITH_ZERO_EGRESS_ENV).ok();
    resolve_privacy_mode_with_env(user_air_gap, opt_in_hybrid, env_val.as_deref())
}

/// Deterministic helper for resolving privacy mode with an injected env string (used in unit tests).
pub fn resolve_privacy_mode_with_env(
    user_air_gap: bool,
    opt_in_hybrid: bool,
    zero_egress_env: Option<&str>,
) -> LookupPrivacyMode {
    let env_locks_offline = zero_egress_env.is_some_and(|v| {
        let norm = v.trim().to_ascii_lowercase();
        matches!(norm.as_str(), "1" | "true" | "yes" | "on")
    });
    if env_locks_offline || user_air_gap || !opt_in_hybrid {
        LookupPrivacyMode::StrictOffline
    } else {
        LookupPrivacyMode::KAnonymityAndBlurred
    }
}

/// Validates a standard 27-character InChIKey (`XXXXXXXXXXXXXX-YYYYYYYYYY-Z`).
pub fn validate_inchikey(inchikey: &str) -> Result<String, LookupError> {
    let trimmed = inchikey.trim().to_ascii_uppercase();
    let bytes = trimmed.as_bytes();
    if bytes.len() != 27 || bytes[14] != b'-' || bytes[25] != b'-' {
        return Err(LookupError::InvalidInchiKey {
            value: inchikey.to_string(),
        });
    }
    let valid_blocks = bytes[0..14].iter().all(|b| b.is_ascii_uppercase())
        && bytes[15..25].iter().all(|b| b.is_ascii_uppercase())
        && bytes[26].is_ascii_uppercase();
    if !valid_blocks {
        return Err(LookupError::InvalidInchiKey {
            value: inchikey.to_string(),
        });
    }
    Ok(trimmed)
}

/// Outbound-safe payload for k-anonymity InChIKey prefix lookup (contains ONLY 4 prefix chars).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KAnonymityOutboundPayload {
    pub inchikey_prefix_4: String,
    pub mode: String,
}

/// K-anonymity bucket produced by [`k_anonymity_inchikey_prefix`].
///
/// The full InChIKey and 14-char connectivity layer stay strictly local (`#[serde(skip)]`) so
/// they can NEVER be serialized into an outbound network request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KAnonymityPrefixQuery {
    /// The ONLY 4 characters permitted to leave the machine in hybrid mode (`InChIKey[0..4]`).
    pub prefix_4: String,
    /// Exact serialized JSON body permitted for outbound federated lookup.
    pub outbound_payload_json: String,
    #[serde(skip)]
    local_full_inchikey: String,
    #[serde(skip)]
    local_connectivity_layer: String,
}

impl KAnonymityPrefixQuery {
    /// Local-only post-filter verifier: checks whether a candidate InChIKey returned in the
    /// 4-character bucket matches the user's true molecule (exact or connectivity-layer).
    pub fn matches_local_candidate(
        &self,
        candidate_inchikey: &str,
        connectivity_layer_only: bool,
    ) -> bool {
        let Ok(norm) = validate_inchikey(candidate_inchikey) else {
            return false;
        };
        if connectivity_layer_only {
            norm[0..14] == self.local_connectivity_layer
        } else {
            norm == self.local_full_inchikey
        }
    }

    /// Returns the local 14-char connectivity layer for local shard filtering (never transmitted).
    pub fn local_connectivity_layer(&self) -> &str {
        &self.local_connectivity_layer
    }
}

/// Validates a standard 27-character InChIKey and emits ONLY its 4-character k-anonymity prefix
/// bucket (`InChIKey[0..4]`) plus a local post-filter verifier.
pub fn k_anonymity_inchikey_prefix(inchikey: &str) -> Result<KAnonymityPrefixQuery, LookupError> {
    let norm = validate_inchikey(inchikey)?;
    let prefix_4 = norm[0..4].to_string();
    let payload = KAnonymityOutboundPayload {
        inchikey_prefix_4: prefix_4.clone(),
        mode: "k_anonymity_prefix_4".to_string(),
    };
    let outbound_payload_json = serde_json::to_string(&payload)?;
    Ok(KAnonymityPrefixQuery {
        prefix_4,
        outbound_payload_json,
        local_connectivity_layer: norm[0..14].to_string(),
        local_full_inchikey: norm,
    })
}

// ============================================================================
// Pure-Rust SMILES Graph Parser + Reaction-Center Blurring
// ============================================================================

/// Maximum allowed input length (in bytes) for pure-Rust SMILES parsing.
pub const MAX_SMILES_BYTES: usize = 8_192;

/// Maximum allowed atom count for pure-Rust SMILES parsing.
pub const MAX_SMILES_ATOMS: usize = 2_048;

/// Split a 2-part (`reactants>>products`) or 3-part (`reactants>agents>products`) reaction SMILES
/// into `(reactants, products)`.
pub(crate) fn split_reaction_smiles(raw: &str) -> Option<(&str, &str)> {
    let trimmed = raw.trim();
    if let Some((lhs, rhs)) = trimmed.split_once(">>") {
        let l = lhs.trim();
        let r = rhs.trim();
        if !l.is_empty() && !r.is_empty() {
            return Some((l, r));
        }
        return None;
    }
    let mut parts = trimmed.split('>');
    let reactants = parts.next()?.trim();
    let _agents = parts.next()?;
    let products = parts.next()?.trim();
    if parts.next().is_some() || reactants.is_empty() || products.is_empty() {
        return None;
    }
    Some((reactants, products))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum BondOrder {
    Single,
    Double,
    Triple,
    Aromatic,
}

impl BondOrder {
    fn symbol(self, from_arom: bool, to_arom: bool) -> &'static str {
        match self {
            BondOrder::Single => {
                if from_arom && to_arom {
                    "-"
                } else {
                    ""
                }
            }
            BondOrder::Double => "=",
            BondOrder::Triple => "#",
            BondOrder::Aromatic => {
                if from_arom && to_arom {
                    ""
                } else {
                    ":"
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SmilesAtom {
    element: String,
    aromatic: bool,
    bracketed: bool,
    raw_token: String,
    charge: i8,
    explicit_h: u8,
    is_dummy: bool,
}

#[derive(Debug, Clone)]
struct SmilesGraph {
    atoms: Vec<SmilesAtom>,
    adj: Vec<Vec<(usize, BondOrder)>>,
}

impl SmilesGraph {
    fn new() -> Self {
        Self {
            atoms: Vec::new(),
            adj: Vec::new(),
        }
    }

    fn add_atom(&mut self, atom: SmilesAtom) -> usize {
        let id = self.atoms.len();
        self.atoms.push(atom);
        self.adj.push(Vec::new());
        id
    }

    fn add_bond(&mut self, u: usize, v: usize, order: BondOrder) {
        if u == v {
            return;
        }
        if !self.adj[u].iter().any(|(nb, _)| *nb == v) {
            self.adj[u].push((v, order));
            self.adj[v].push((u, order));
        }
    }

    /// Radius-1 local chemical signature for graph-diff reaction-center detection.
    fn atom_signature(&self, idx: usize) -> String {
        let a = &self.atoms[idx];
        let mut neighbors: Vec<String> = self.adj[idx]
            .iter()
            .map(|(nb, bo)| {
                let na = &self.atoms[*nb];
                let bo_ch = match bo {
                    BondOrder::Single => '1',
                    BondOrder::Double => '2',
                    BondOrder::Triple => '3',
                    BondOrder::Aromatic => 'a',
                };
                format!(
                    "{}:{}:{}:{}",
                    bo_ch,
                    na.element,
                    if na.aromatic { 1 } else { 0 },
                    self.adj[*nb].len()
                )
            })
            .collect();
        neighbors.sort();
        format!(
            "{}|{}|{}|{}|[{}]",
            a.element,
            if a.aromatic { 1 } else { 0 },
            a.charge,
            self.adj[idx].len(),
            neighbors.join(",")
        )
    }

    /// Connected components of the SMILES graph (one per `.`-separated molecule).
    fn components(&self) -> Vec<Vec<usize>> {
        let mut visited = vec![false; self.atoms.len()];
        let mut comps = Vec::new();
        for start in 0..self.atoms.len() {
            if visited[start] {
                continue;
            }
            let mut comp = Vec::new();
            let mut q = VecDeque::new();
            visited[start] = true;
            q.push_back(start);
            while let Some(u) = q.pop_front() {
                comp.push(u);
                for &(v, _) in &self.adj[u] {
                    if !visited[v] {
                        visited[v] = true;
                        q.push_back(v);
                    }
                }
            }
            comps.push(comp);
        }
        comps
    }

    /// Detect functional group tags around a set of seed/reactive atoms.
    fn detect_fg_tags(&self, focus_atoms: &BTreeSet<usize>) -> BTreeSet<String> {
        let mut tags = BTreeSet::new();
        for &u in focus_atoms {
            let a = &self.atoms[u];
            let el = a.element.as_str();
            let nbs = &self.adj[u];

            // Halides & aryl halides
            if matches!(el, "Br" | "I" | "Cl" | "F") {
                if nbs.iter().any(|(v, _)| self.atoms[*v].aromatic) {
                    tags.insert(format!("aryl_{}", el.to_ascii_lowercase()));
                    tags.insert("aryl_halide".to_string());
                } else {
                    tags.insert("alkyl_halide".to_string());
                }
            }

            // Boron / boronic acids & esters
            if el == "B" {
                let o_count = nbs
                    .iter()
                    .filter(|(v, _)| self.atoms[*v].element == "O")
                    .count();
                if o_count >= 2 {
                    tags.insert("boronic_acid_or_ester".to_string());
                } else {
                    tags.insert("organoboron".to_string());
                }
            }

            // Carbonyls, carboxylic acids, amides, esters, nitriles, alkynes, alkenes
            if el == "C" {
                let has_double_o = nbs
                    .iter()
                    .any(|(v, bo)| *bo == BondOrder::Double && self.atoms[*v].element == "O");
                let has_single_o = nbs
                    .iter()
                    .any(|(v, bo)| *bo == BondOrder::Single && self.atoms[*v].element == "O");
                let has_single_n = nbs
                    .iter()
                    .any(|(v, bo)| *bo == BondOrder::Single && self.atoms[*v].element == "N");
                let has_triple_n = nbs
                    .iter()
                    .any(|(v, bo)| *bo == BondOrder::Triple && self.atoms[*v].element == "N");
                let has_triple_c = nbs
                    .iter()
                    .any(|(v, bo)| *bo == BondOrder::Triple && self.atoms[*v].element == "C");
                let has_double_c = nbs
                    .iter()
                    .any(|(v, bo)| *bo == BondOrder::Double && self.atoms[*v].element == "C");

                if has_double_o && has_single_n && has_single_o {
                    tags.insert("carbamate".to_string());
                } else if has_double_o && has_single_n {
                    tags.insert("amide".to_string());
                } else if has_double_o && has_single_o {
                    // Distinguish acid vs ester by degree of single-bonded O
                    let is_acid = nbs.iter().any(|(v, bo)| {
                        *bo == BondOrder::Single
                            && self.atoms[*v].element == "O"
                            && self.adj[*v].len() == 1
                    });
                    if is_acid {
                        tags.insert("carboxylic_acid".to_string());
                    } else {
                        tags.insert("ester".to_string());
                    }
                } else if has_double_o {
                    if nbs.len() <= 2 {
                        tags.insert("aldehyde".to_string());
                    } else {
                        tags.insert("ketone".to_string());
                    }
                }
                if has_triple_n {
                    tags.insert("nitrile".to_string());
                }
                if has_triple_c {
                    tags.insert("alkyne".to_string());
                }
                if has_double_c {
                    tags.insert("alkene".to_string());
                }
                // Biaryl junction: aromatic C single-bonded to another aromatic C
                if a.aromatic
                    && nbs
                        .iter()
                        .any(|(v, bo)| *bo == BondOrder::Single && self.atoms[*v].aromatic)
                {
                    tags.insert("biaryl_bond".to_string());
                }
            }

            // Amines, anilines, azides, nitro
            if el == "N" {
                let double_o = nbs
                    .iter()
                    .filter(|(v, bo)| *bo == BondOrder::Double && self.atoms[*v].element == "O")
                    .count();
                let total_o = nbs
                    .iter()
                    .filter(|(v, _)| self.atoms[*v].element == "O")
                    .count();
                let n_nbs = nbs
                    .iter()
                    .filter(|(v, _)| self.atoms[*v].element == "N")
                    .count();
                if total_o >= 2 || double_o >= 1 && total_o >= 2 {
                    tags.insert("nitro".to_string());
                } else if n_nbs >= 2 {
                    tags.insert("azide".to_string());
                } else if !a.aromatic {
                    let has_carbonyl_nb = nbs.iter().any(|(v, _)| {
                        self.atoms[*v].element == "C"
                            && self.adj[*v].iter().any(|(w, bo)| {
                                *bo == BondOrder::Double && self.atoms[*w].element == "O"
                            })
                    });
                    if !has_carbonyl_nb {
                        if nbs.iter().any(|(v, _)| self.atoms[*v].aromatic) {
                            tags.insert("aniline_or_arylamine".to_string());
                        } else {
                            tags.insert("amine".to_string());
                        }
                    }
                }
            }

            // Alcohols / phenols / ethers
            if el == "O" && !a.aromatic {
                let bonded_to_c = nbs
                    .iter()
                    .all(|(v, bo)| *bo == BondOrder::Single && self.atoms[*v].element == "C");
                let bonded_to_carbonyl = nbs.iter().any(|(v, _)| {
                    self.atoms[*v].element == "C"
                        && self.adj[*v].iter().any(|(w, bo)| {
                            *bo == BondOrder::Double && self.atoms[*w].element == "O"
                        })
                });
                if bonded_to_c && !bonded_to_carbonyl && nbs.len() == 1 {
                    if nbs.iter().any(|(v, _)| self.atoms[*v].aromatic) {
                        tags.insert("phenol".to_string());
                    } else {
                        tags.insert("alcohol".to_string());
                    }
                }
            }

            // Silyl protecting groups
            if el == "Si" {
                tags.insert("silyl_group".to_string());
            }

            // Sulfonyl / triflate
            if el == "S" {
                let double_o = nbs
                    .iter()
                    .filter(|(v, bo)| *bo == BondOrder::Double && self.atoms[*v].element == "O")
                    .count();
                if double_o >= 2 {
                    tags.insert("sulfonyl_or_triflate".to_string());
                }
            }
        }
        tags
    }

    /// Expands `retained` so that whenever any atom of an aromatic ring is retained,
    /// all atoms of that aromatic ring (2-edge-connected aromatic ring system) are retained,
    /// preventing aromatic rings from being severed into unkekulizable open-chain lowercase `c` fragments.
    fn expand_retained_aromatic_rings(&self, retained: &BTreeSet<usize>) -> BTreeSet<usize> {
        let mut expanded = retained.clone();
        let n = self.atoms.len();
        if n == 0 || !retained.iter().any(|&u| self.atoms[u].aromatic) {
            return expanded;
        }

        // Build adjacency restricted to aromatic bonds between aromatic atoms.
        let mut arom_adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        for u in 0..n {
            if !self.atoms[u].aromatic {
                continue;
            }
            for &(v, bo) in &self.adj[u] {
                if self.atoms[v].aromatic && bo == BondOrder::Aromatic {
                    arom_adj[u].push(v);
                }
            }
        }

        // Iterative Tarjan bridge-finding on the aromatic subgraph so non-cycle inter-ring
        // bridges (e.g. `c1ccccc1c2ccccc2` written without `-`) do NOT merge distinct rings.
        let mut disc = vec![0usize; n];
        let mut low = vec![0usize; n];
        let mut parent = vec![usize::MAX; n];
        let mut bridges: BTreeSet<(usize, usize)> = BTreeSet::new();
        let mut timer = 0usize;

        for start in 0..n {
            if arom_adj[start].is_empty() || disc[start] != 0 {
                continue;
            }
            timer += 1;
            disc[start] = timer;
            low[start] = timer;
            let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
            while let Some((u, idx)) = stack.last_mut() {
                let u = *u;
                if *idx < arom_adj[u].len() {
                    let v = arom_adj[u][*idx];
                    *idx += 1;
                    if disc[v] == 0 {
                        parent[v] = u;
                        timer += 1;
                        disc[v] = timer;
                        low[v] = timer;
                        stack.push((v, 0));
                    } else if v != parent[u] && disc[v] < low[u] {
                        low[u] = disc[v];
                    }
                } else {
                    stack.pop();
                    let p = parent[u];
                    if p != usize::MAX {
                        if low[u] < low[p] {
                            low[p] = low[u];
                        }
                        if low[u] > disc[p] {
                            let edge = if p < u { (p, u) } else { (u, p) };
                            bridges.insert(edge);
                        }
                    }
                }
            }
        }

        // Find connected components of non-bridge aromatic edges (2-edge-connected ring systems).
        let mut seen = vec![false; n];
        for start in 0..n {
            if seen[start] || arom_adj[start].is_empty() {
                continue;
            }
            let mut comp = Vec::new();
            let mut q = VecDeque::new();
            seen[start] = true;
            q.push_back(start);
            while let Some(u) = q.pop_front() {
                comp.push(u);
                for &v in &arom_adj[u] {
                    let edge = if u < v { (u, v) } else { (v, u) };
                    if !bridges.contains(&edge) && !seen[v] {
                        seen[v] = true;
                        q.push_back(v);
                    }
                }
            }
            if comp.len() >= 3 && comp.iter().any(|u| retained.contains(u)) {
                for u in comp {
                    expanded.insert(u);
                }
            }
        }

        expanded
    }

    /// Extracts a blurred subgraph containing `retained` atoms (completing any partially retained
    /// aromatic rings) and replacing every severed edge to a stripped peripheral atom with a dummy
    /// attachment point `[*]`.
    fn extract_blurred_subgraph(&self, retained: &BTreeSet<usize>) -> SmilesGraph {
        let effective_retained = self.expand_retained_aromatic_rings(retained);
        let mut out = SmilesGraph::new();
        let mut old_to_new: HashMap<usize, usize> = HashMap::new();

        for &u in &effective_retained {
            let new_id = out.add_atom(self.atoms[u].clone());
            old_to_new.insert(u, new_id);
        }

        for &u in &effective_retained {
            let nu = old_to_new[&u];
            for &(v, bo) in &self.adj[u] {
                if let Some(&nv) = old_to_new.get(&v) {
                    if u < v {
                        out.add_bond(nu, nv, bo);
                    }
                } else {
                    // Replace severed peripheral scaffold branch with dummy attachment point `[*]`
                    let dummy_id = out.add_atom(SmilesAtom {
                        element: "*".to_string(),
                        aromatic: false,
                        bracketed: true,
                        raw_token: "[*]".to_string(),
                        charge: 0,
                        explicit_h: 0,
                        is_dummy: true,
                    });
                    let attach_bo = match bo {
                        BondOrder::Aromatic => BondOrder::Single,
                        other => other,
                    };
                    out.add_bond(nu, dummy_id, attach_bo);
                }
            }
        }
        out
    }

    /// Serializes this graph into clean SMILES (preserving rings, branches, aromaticity, and `[*]`)
    /// using explicit iterative stacks so long chains never overflow the call stack.
    fn to_smiles(&self) -> String {
        if self.atoms.is_empty() {
            return String::new();
        }
        let comps = self.components();
        let mut comp_strings = Vec::with_capacity(comps.len());

        fn format_atom(a: &SmilesAtom) -> String {
            if a.is_dummy {
                return "[*]".to_string();
            }
            if a.bracketed {
                return a.raw_token.clone();
            }
            if a.aromatic {
                a.element.to_ascii_lowercase()
            } else {
                a.element.clone()
            }
        }

        fn format_ring(num: usize) -> String {
            if num < 10 {
                num.to_string()
            } else {
                format!("%{num}")
            }
        }

        enum EmitOp {
            Node(usize),
            Text(&'static str),
            CloseParen,
        }

        for comp in comps {
            // Iterative DFS spanning tree + ring-closure back-edges
            let start = comp[0];
            let mut visited = BTreeSet::new();
            let mut parent: HashMap<usize, usize> = HashMap::new();
            let mut children: HashMap<usize, Vec<(usize, BondOrder)>> = HashMap::new();
            // Value: (ring_num, other_atom, bond_order, is_opening_end)
            let mut ring_closures: HashMap<usize, Vec<(usize, usize, BondOrder, bool)>> =
                HashMap::new();
            let mut recorded_back_edges: BTreeSet<(usize, usize)> = BTreeSet::new();
            let mut next_ring_num: usize = 1;

            visited.insert(start);
            let mut dfs_stack: Vec<(usize, usize)> = vec![(start, 0)];
            while let Some((u, idx)) = dfs_stack.last_mut() {
                let u = *u;
                if *idx >= self.adj[u].len() {
                    dfs_stack.pop();
                    continue;
                }
                let (v, bo) = self.adj[u][*idx];
                *idx += 1;
                if !visited.contains(&v) {
                    visited.insert(v);
                    parent.insert(v, u);
                    children.entry(u).or_default().push((v, bo));
                    dfs_stack.push((v, 0));
                } else if parent.get(&u).copied() != Some(v) {
                    let edge = if u < v { (u, v) } else { (v, u) };
                    if recorded_back_edges.insert(edge) {
                        let rnum = next_ring_num;
                        next_ring_num += 1;
                        // `v` is an ancestor visited before `u`, so `v` is the opening end
                        // emitted first in preorder; emit explicit ring-closure bond symbol there.
                        ring_closures
                            .entry(v)
                            .or_default()
                            .push((rnum, u, bo, true));
                        ring_closures
                            .entry(u)
                            .or_default()
                            .push((rnum, v, bo, false));
                    }
                }
            }

            let mut s = String::new();
            let mut emit_stack: Vec<EmitOp> = vec![EmitOp::Node(start)];
            while let Some(op) = emit_stack.pop() {
                match op {
                    EmitOp::CloseParen => s.push(')'),
                    EmitOp::Text(t) => s.push_str(t),
                    EmitOp::Node(u) => {
                        s.push_str(&format_atom(&self.atoms[u]));
                        if let Some(rings) = ring_closures.get(&u) {
                            for &(rnum, other, bo, is_opening) in rings {
                                if is_opening
                                    && (matches!(bo, BondOrder::Double | BondOrder::Triple)
                                        || (bo == BondOrder::Single
                                            && self.atoms[u].aromatic
                                            && self.atoms[other].aromatic))
                                {
                                    s.push_str(
                                        bo.symbol(
                                            self.atoms[u].aromatic,
                                            self.atoms[other].aromatic,
                                        ),
                                    );
                                }
                                s.push_str(&format_ring(rnum));
                            }
                        }
                        if let Some(ch) = children.get(&u) {
                            let count = ch.len();
                            for (idx, &(v, bo)) in ch.iter().enumerate().rev() {
                                let bond_sym =
                                    bo.symbol(self.atoms[u].aromatic, self.atoms[v].aromatic);
                                let is_last = idx + 1 == count;
                                if !is_last {
                                    emit_stack.push(EmitOp::CloseParen);
                                    emit_stack.push(EmitOp::Node(v));
                                    if !bond_sym.is_empty() {
                                        emit_stack.push(EmitOp::Text(bond_sym));
                                    }
                                    emit_stack.push(EmitOp::Text("("));
                                } else {
                                    emit_stack.push(EmitOp::Node(v));
                                    if !bond_sym.is_empty() {
                                        emit_stack.push(EmitOp::Text(bond_sym));
                                    }
                                }
                            }
                        }
                    }
                }
            }

            comp_strings.push(s);
        }

        comp_strings.sort();
        comp_strings.join(".")
    }
}

/// Pure-Rust SMILES parser supporting organic subset, aromatic atoms, bracketed atoms,
/// stereochemistry tokens, branches, multi-digit ring closures, and disconnected components.
fn parse_smiles_graph(input: &str) -> Result<SmilesGraph, LookupError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(LookupError::InvalidSmiles {
            value: input.to_string(),
            reason: "empty SMILES string".to_string(),
        });
    }
    if trimmed.len() > MAX_SMILES_BYTES {
        return Err(LookupError::InvalidSmiles {
            value: format!(
                "{}...(truncated, {} bytes)",
                trimmed.chars().take(64).collect::<String>(),
                trimmed.len()
            ),
            reason: format!("SMILES exceeds maximum length of {MAX_SMILES_BYTES} bytes"),
        });
    }

    let bytes = trimmed.as_bytes();
    let mut i = 0;
    let mut graph = SmilesGraph::new();
    let mut branch_stack: Vec<Option<usize>> = Vec::new();
    let mut current_atom: Option<usize> = None;
    let mut pending_bond: Option<BondOrder> = None;
    let mut open_rings: HashMap<usize, (usize, Option<BondOrder>)> = HashMap::new();

    while i < bytes.len() {
        let ch = bytes[i] as char;
        match ch {
            '.' => {
                current_atom = None;
                pending_bond = None;
                i += 1;
            }
            '(' => {
                branch_stack.push(current_atom);
                i += 1;
            }
            ')' => {
                current_atom = branch_stack.pop().ok_or_else(|| LookupError::InvalidSmiles {
                    value: input.to_string(),
                    reason: "unmatched closing parenthesis ')'".to_string(),
                })?;
                pending_bond = None;
                i += 1;
            }
            '-' => {
                pending_bond = Some(BondOrder::Single);
                i += 1;
            }
            '=' => {
                pending_bond = Some(BondOrder::Double);
                i += 1;
            }
            '#' => {
                pending_bond = Some(BondOrder::Triple);
                i += 1;
            }
            ':' => {
                pending_bond = Some(BondOrder::Aromatic);
                i += 1;
            }
            '/' | '\\' => {
                // Cis/trans directional single bond marker
                pending_bond = Some(BondOrder::Single);
                i += 1;
            }
            '0'..='9' | '%' => {
                let ring_num = if ch == '%' {
                    if i + 2 >= bytes.len()
                        || !bytes[i + 1].is_ascii_digit()
                        || !bytes[i + 2].is_ascii_digit()
                    {
                        return Err(LookupError::InvalidSmiles {
                            value: input.to_string(),
                            reason: "invalid or truncated %NN ring closure".to_string(),
                        });
                    }
                    let n = ((bytes[i + 1] - b'0') as usize) * 10
                        + ((bytes[i + 2] - b'0') as usize);
                    i += 3;
                    n
                } else {
                    i += 1;
                    (ch as u8 - b'0') as usize
                };

                let u = current_atom.ok_or_else(|| LookupError::InvalidSmiles {
                    value: input.to_string(),
                    reason: "ring closure digit without preceding atom".to_string(),
                })?;

                if let Some((v, open_bo)) = open_rings.remove(&ring_num) {
                    let bo = pending_bond.or(open_bo).unwrap_or_else(|| {
                        if graph.atoms[u].aromatic && graph.atoms[v].aromatic {
                            BondOrder::Aromatic
                        } else {
                            BondOrder::Single
                        }
                    });
                    graph.add_bond(u, v, bo);
                } else {
                    open_rings.insert(ring_num, (u, pending_bond));
                }
                pending_bond = None;
            }
            '[' => {
                if graph.atoms.len() >= MAX_SMILES_ATOMS {
                    return Err(LookupError::InvalidSmiles {
                        value: format!(
                            "{}...(truncated)",
                            trimmed.chars().take(64).collect::<String>()
                        ),
                        reason: format!("SMILES exceeds maximum atom count of {MAX_SMILES_ATOMS}"),
                    });
                }
                let start = i;
                let Some(rel_end) = trimmed[i..].find(']') else {
                    return Err(LookupError::InvalidSmiles {
                        value: input.to_string(),
                        reason: "unclosed bracket atom '['".to_string(),
                    });
                };
                let end = i + rel_end;
                let inner = &trimmed[start + 1..end];
                if inner.is_empty() {
                    return Err(LookupError::InvalidSmiles {
                        value: input.to_string(),
                        reason: "empty bracket atom '[]'".to_string(),
                    });
                }
                let raw_token = trimmed[start..=end].to_string();
                let atom = parse_bracket_atom(inner, raw_token)?;
                let id = graph.add_atom(atom);
                if let Some(prev) = current_atom {
                    let bo = pending_bond.unwrap_or_else(|| {
                        if graph.atoms[prev].aromatic && graph.atoms[id].aromatic {
                            BondOrder::Aromatic
                        } else {
                            BondOrder::Single
                        }
                    });
                    graph.add_bond(prev, id, bo);
                }
                current_atom = Some(id);
                pending_bond = None;
                i = end + 1;
            }
            '*' => {
                if graph.atoms.len() >= MAX_SMILES_ATOMS {
                    return Err(LookupError::InvalidSmiles {
                        value: format!(
                            "{}...(truncated)",
                            trimmed.chars().take(64).collect::<String>()
                        ),
                        reason: format!("SMILES exceeds maximum atom count of {MAX_SMILES_ATOMS}"),
                    });
                }
                let id = graph.add_atom(SmilesAtom {
                    element: "*".to_string(),
                    aromatic: false,
                    bracketed: true,
                    raw_token: "[*]".to_string(),
                    charge: 0,
                    explicit_h: 0,
                    is_dummy: true,
                });
                if let Some(prev) = current_atom {
                    let bo = pending_bond.unwrap_or(BondOrder::Single);
                    graph.add_bond(prev, id, bo);
                }
                current_atom = Some(id);
                pending_bond = None;
                i += 1;
            }
            'A'..='Z' | 'a'..='z' => {
                if graph.atoms.len() >= MAX_SMILES_ATOMS {
                    return Err(LookupError::InvalidSmiles {
                        value: format!(
                            "{}...(truncated)",
                            trimmed.chars().take(64).collect::<String>()
                        ),
                        reason: format!("SMILES exceeds maximum atom count of {MAX_SMILES_ATOMS}"),
                    });
                }
                let (element, aromatic, advance) = if ch == 'C'
                    && i + 1 < bytes.len()
                    && bytes[i + 1] == b'l'
                {
                    ("Cl".to_string(), false, 2)
                } else if ch == 'B' && i + 1 < bytes.len() && bytes[i + 1] == b'r' {
                    ("Br".to_string(), false, 2)
                } else if matches!(ch, 'b' | 'c' | 'n' | 'o' | 'p' | 's') {
                    (ch.to_ascii_uppercase().to_string(), true, 1)
                } else if matches!(ch, 'B' | 'C' | 'N' | 'O' | 'P' | 'S' | 'F' | 'I') {
                    (ch.to_string(), false, 1)
                } else {
                    return Err(LookupError::InvalidSmiles {
                        value: input.to_string(),
                        reason: format!("unexpected unbracketed atom character '{ch}' at byte {i}"),
                    });
                };

                let raw_token = trimmed[i..i + advance].to_string();
                let id = graph.add_atom(SmilesAtom {
                    element,
                    aromatic,
                    bracketed: false,
                    raw_token,
                    charge: 0,
                    explicit_h: 0,
                    is_dummy: false,
                });
                if let Some(prev) = current_atom {
                    let bo = pending_bond.unwrap_or_else(|| {
                        if graph.atoms[prev].aromatic && graph.atoms[id].aromatic {
                            BondOrder::Aromatic
                        } else {
                            BondOrder::Single
                        }
                    });
                    graph.add_bond(prev, id, bo);
                }
                current_atom = Some(id);
                pending_bond = None;
                i += advance;
            }
            other if other.is_ascii_whitespace() => {
                // Stop at whitespace (SMILES files often carry an ID after whitespace)
                break;
            }
            other => {
                return Err(LookupError::InvalidSmiles {
                    value: input.to_string(),
                    reason: format!("unexpected SMILES token '{other}' at byte {i}"),
                });
            }
        }
    }

    if !branch_stack.is_empty() {
        return Err(LookupError::InvalidSmiles {
            value: input.to_string(),
            reason: "unclosed branch '('".to_string(),
        });
    }
    if !open_rings.is_empty() {
        return Err(LookupError::InvalidSmiles {
            value: input.to_string(),
            reason: format!("unclosed ring closure(s): {:?}", open_rings.keys().collect::<Vec<_>>()),
        });
    }
    if graph.atoms.is_empty() {
        return Err(LookupError::InvalidSmiles {
            value: input.to_string(),
            reason: "no atoms parsed from SMILES".to_string(),
        });
    }

    Ok(graph)
}

fn parse_bracket_atom(inner: &str, raw_token: String) -> Result<SmilesAtom, LookupError> {
    let bytes = inner.as_bytes();
    let mut i = 0;
    // Skip optional isotope digits
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i >= bytes.len() {
        return Err(LookupError::InvalidSmiles {
            value: raw_token,
            reason: "missing element symbol inside brackets".to_string(),
        });
    }
    if bytes[i] == b'*' {
        return Ok(SmilesAtom {
            element: "*".to_string(),
            aromatic: false,
            bracketed: true,
            raw_token: "[*]".to_string(),
            charge: 0,
            explicit_h: 0,
            is_dummy: true,
        });
    }

    if !bytes[i].is_ascii_alphabetic() {
        return Err(LookupError::InvalidSmiles {
            value: raw_token,
            reason: "invalid element symbol inside brackets".to_string(),
        });
    }
    let first = bytes[i] as char;
    let aromatic = first.is_ascii_lowercase();
    let mut element = String::new();
    element.push(first.to_ascii_uppercase());
    i += 1;
    if !aromatic && i < bytes.len() && bytes[i].is_ascii_lowercase() {
        element.push(bytes[i] as char);
        i += 1;
    }

    // Parse remaining tokens for explicit H count and formal charge
    let rest = &inner[i..];
    let mut explicit_h: u8 = 0;
    let mut charge: i8 = 0;
    let rbytes = rest.as_bytes();
    let mut j = 0;
    while j < rbytes.len() {
        match rbytes[j] {
            b'@' => j += 1,
            b'H' => {
                j += 1;
                if j < rbytes.len() && rbytes[j].is_ascii_digit() {
                    explicit_h = rbytes[j] - b'0';
                    j += 1;
                } else {
                    explicit_h = 1;
                }
            }
            b'+' => {
                j += 1;
                if j < rbytes.len() && rbytes[j].is_ascii_digit() {
                    charge += (rbytes[j] - b'0') as i8;
                    j += 1;
                } else {
                    charge += 1;
                }
            }
            b'-' => {
                j += 1;
                if j < rbytes.len() && rbytes[j].is_ascii_digit() {
                    charge -= (rbytes[j] - b'0') as i8;
                    j += 1;
                } else {
                    charge -= 1;
                }
            }
            b':' => {
                // Atom map number (:1) — strip from raw_token so blurred SMILES stays clean
                break;
            }
            _ => j += 1,
        }
    }

    // Remove atom map suffix (e.g. [C:1] -> [C]) if present
    let clean_raw = if let Some(colon_pos) = raw_token.find(':') {
        format!("{}]", &raw_token[..colon_pos])
    } else {
        raw_token
    };

    Ok(SmilesAtom {
        element,
        aromatic,
        bracketed: true,
        raw_token: clean_raw,
        charge,
        explicit_h,
        is_dummy: false,
    })
}

fn bfs_neighborhood(graph: &SmilesGraph, seeds: &BTreeSet<usize>, radius: usize) -> BTreeSet<usize> {
    let mut retained = BTreeSet::new();
    let mut queue = VecDeque::new();
    for &s in seeds {
        if retained.insert(s) {
            queue.push_back((s, 0usize));
        }
    }
    while let Some((u, dist)) = queue.pop_front() {
        if dist >= radius {
            continue;
        }
        for &(v, _) in &graph.adj[u] {
            if retained.insert(v) {
                queue.push_back((v, dist + 1));
            }
        }
    }
    retained
}

/// Identifies reactive seed atoms in `target` whose local radius-1 environment signature
/// occurs in excess compared to `reference`, preferring atoms clustered near reactive heteroatoms/changes.
fn find_reactive_seeds(target: &SmilesGraph, reference: &SmilesGraph) -> BTreeSet<usize> {
    let mut ref_counts: HashMap<String, usize> = HashMap::new();
    for i in 0..reference.atoms.len() {
        *ref_counts.entry(reference.atom_signature(i)).or_insert(0) += 1;
    }

    let mut target_by_sig: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for i in 0..target.atoms.len() {
        target_by_sig
            .entry(target.atom_signature(i))
            .or_default()
            .push(i);
    }

    // First pass: atoms with unique/unmatched signatures (zero count in reference).
    let mut definitely_changed = BTreeSet::new();
    let mut surplus_groups: Vec<(usize, Vec<usize>)> = Vec::new();
    for (sig, indices) in target_by_sig {
        let ref_n = ref_counts.get(&sig).copied().unwrap_or(0);
        if ref_n == 0 {
            for idx in indices {
                definitely_changed.insert(idx);
            }
        } else if indices.len() > ref_n {
            surplus_groups.push((indices.len() - ref_n, indices));
        }
    }

    // Second pass: for surplus groups (e.g. a second amide formed when scaffold already had one),
    // pick the atoms closest to `definitely_changed` (or reactive heteroatoms).
    let mut seeds = definitely_changed.clone();
    for (excess, mut indices) in surplus_groups {
        indices.sort_by_key(|&idx| {
            let adj_changed = target.adj[idx]
                .iter()
                .any(|(nb, _)| definitely_changed.contains(nb));
            let is_hetero = target.atoms[idx].element != "C";
            (!adj_changed, !is_hetero, idx)
        });
        for idx in indices.into_iter().take(excess) {
            seeds.insert(idx);
        }
    }

    // Fallback if two identical molecules were supplied: pick heteroatoms or index 0.
    if seeds.is_empty() && !target.atoms.is_empty() {
        for (i, a) in target.atoms.iter().enumerate() {
            if a.element != "C" {
                seeds.insert(i);
            }
        }
        if seeds.is_empty() {
            seeds.insert(0);
        }
    }

    seeds
}

/// Exact outbound payload permitted for blurred reaction-center lookup (NEVER includes original SMILES).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlurredReactionOutboundPayload {
    pub blurred_reaction_smiles: String,
    pub reactive_center_tags: Vec<String>,
    pub radius_bonds: usize,
    pub mode: String,
}

/// Visual preview returned by [`blur_reaction_center`] so the user can inspect and approve
/// the exact peripheral-stripped stub before any byte leaves the machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlurredReactionPreview {
    /// Original full reaction SMILES (local preview only — NEVER included in `outbound_payload_json`).
    pub original_reaction_smiles: String,
    /// Peripheral-stripped reaction SMILES with dummy attachment points `[*]`.
    pub blurred_reaction_smiles: String,
    /// Detected reactive functional-group tags around the transformation center.
    pub reactive_center_tags: Vec<String>,
    /// Radius in bonds retained around reactive center atoms (default `2`).
    pub radius_bonds: usize,
    /// Total heavy atoms stripped across reactants and products.
    pub atoms_stripped: usize,
    /// Total heavy atoms retained (excluding synthetic `[*]` dummy markers).
    pub atoms_retained: usize,
    /// Exact JSON string that would be transmitted if the user approves opt-in hybrid lookup.
    pub outbound_payload_json: String,
}

/// Pure-Rust reaction-center blurrer:
/// parses reactant & product SMILES, detects reactive atoms via graph environment diff,
/// expands by `radius_bonds` (default `2` when `0` is passed? No: exact `radius_bonds` respected,
/// use `2` for standard bench default), strips peripheral proprietary scaffold atoms into dummy
/// attachment points `[*]`, and returns a [`BlurredReactionPreview`].
pub fn blur_reaction_center(
    reactant_smiles: &str,
    product_smiles: &str,
    radius_bonds: usize,
) -> Result<BlurredReactionPreview, LookupError> {
    let r_graph = parse_smiles_graph(reactant_smiles)?;
    let p_graph = parse_smiles_graph(product_smiles)?;

    let r_seeds = find_reactive_seeds(&r_graph, &p_graph);
    let p_seeds = find_reactive_seeds(&p_graph, &r_graph);

    let r_retained = bfs_neighborhood(&r_graph, &r_seeds, radius_bonds);
    let p_retained = bfs_neighborhood(&p_graph, &p_seeds, radius_bonds);

    let mut tags = r_graph.detect_fg_tags(&r_seeds);
    tags.extend(p_graph.detect_fg_tags(&p_seeds));
    let reactive_center_tags: Vec<String> = tags.into_iter().collect();

    let blurred_r = r_graph.extract_blurred_subgraph(&r_retained);
    let blurred_p = p_graph.extract_blurred_subgraph(&p_retained);

    let blurred_reaction_smiles = format!("{}>>{}", blurred_r.to_smiles(), blurred_p.to_smiles());
    let original_reaction_smiles = format!("{}>>{}", reactant_smiles.trim(), product_smiles.trim());

    let atoms_retained = blurred_r.atoms.iter().filter(|a| !a.is_dummy).count()
        + blurred_p.atoms.iter().filter(|a| !a.is_dummy).count();
    let total_original = r_graph.atoms.len() + p_graph.atoms.len();
    let atoms_stripped = total_original.saturating_sub(atoms_retained);

    let outbound_payload = BlurredReactionOutboundPayload {
        blurred_reaction_smiles: blurred_reaction_smiles.clone(),
        reactive_center_tags: reactive_center_tags.clone(),
        radius_bonds,
        mode: "blurred_reaction_center".to_string(),
    };
    let outbound_payload_json = serde_json::to_string(&outbound_payload)?;

    Ok(BlurredReactionPreview {
        original_reaction_smiles,
        blurred_reaction_smiles,
        reactive_center_tags,
        radius_bonds,
        atoms_stripped,
        atoms_retained,
        outbound_payload_json,
    })
}

// ============================================================================
// Federated HTTPS Allowlist, Rate Limiter, SQLite LRU Cache & Egress Audit Log
// ============================================================================

/// Hardcoded HTTPS host allowlist and SSRF/IP/scheme validator.
#[derive(Debug, Clone)]
pub struct FederatedAllowlist {
    allowed_hosts: BTreeSet<String>,
}

impl Default for FederatedAllowlist {
    fn default() -> Self {
        Self {
            allowed_hosts: FEDERATED_HTTPS_ALLOWLIST
                .iter()
                .map(|h| h.to_ascii_lowercase())
                .collect(),
        }
    }
}

impl FederatedAllowlist {
    /// Returns the hardcoded allowlisted HTTPS hosts.
    pub fn allowed_hosts(&self) -> Vec<String> {
        self.allowed_hosts.iter().cloned().collect()
    }

    /// Validates an outbound URL against HTTPS-only, non-IP/non-private host, no embedded
    /// credentials, standard port 443, and exact allowlist domain rules.
    pub fn validate_url(&self, raw_url: &str) -> Result<Url, LookupError> {
        let parsed = Url::parse(raw_url).map_err(|e| LookupError::EgressUrlPolicyViolation {
            reason: format!("invalid URL '{raw_url}': {e}"),
        })?;

        if parsed.scheme() != "https" {
            return Err(LookupError::EgressSchemeNotHttps {
                url: raw_url.to_string(),
            });
        }

        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(LookupError::EgressUrlPolicyViolation {
                reason: "embedded URL credentials are forbidden".to_string(),
            });
        }

        if let Some(port) = parsed.port()
            && port != 443
        {
            return Err(LookupError::EgressUrlPolicyViolation {
                reason: format!("non-443 outbound port {port} is forbidden"),
            });
        }

        let host = parsed.host().ok_or_else(|| LookupError::EgressUrlPolicyViolation {
            reason: "URL is missing a host".to_string(),
        })?;

        match host {
            Host::Ipv4(ip) => {
                return Err(LookupError::EgressPrivateOrIpHost {
                    host: ip.to_string(),
                });
            }
            Host::Ipv6(ip) => {
                return Err(LookupError::EgressPrivateOrIpHost {
                    host: ip.to_string(),
                });
            }
            Host::Domain(domain) => {
                let norm = domain.trim_end_matches('.').to_ascii_lowercase();
                if norm == "localhost"
                    || norm.ends_with(".localhost")
                    || norm.ends_with(".local")
                    || norm.ends_with(".internal")
                    || norm.parse::<IpAddr>().is_ok()
                {
                    return Err(LookupError::EgressPrivateOrIpHost { host: norm });
                }
                if !self.allowed_hosts.contains(&norm) {
                    return Err(LookupError::EgressHostNotAllowed { host: norm });
                }
            }
        }

        Ok(parsed)
    }
}

/// Per-host sliding-window rate limiter.
#[derive(Debug)]
pub struct HostRateLimiter {
    max_requests: usize,
    window: Duration,
    buckets: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl HostRateLimiter {
    pub fn new(max_requests: usize, window: Duration) -> Self {
        Self {
            max_requests: max_requests.max(1),
            window,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    pub fn check_and_record(&self, host: &str) -> Result<(), LookupError> {
        let now = Instant::now();
        let mut guard = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let q = guard.entry(host.to_ascii_lowercase()).or_default();
        while let Some(&front) = q.front() {
            if now.saturating_duration_since(front) >= self.window {
                q.pop_front();
            } else {
                break;
            }
        }
        if q.len() >= self.max_requests {
            let wait = q
                .front()
                .map(|&f| self.window.saturating_sub(now.saturating_duration_since(f)))
                .unwrap_or(self.window);
            return Err(LookupError::RateLimitExceeded {
                host: host.to_string(),
                retry_after_ms: wait.as_millis() as u64,
            });
        }
        q.push_back(now);
        Ok(())
    }
}

/// SQLite-backed LRU cache for opt-in federated responses (kept strictly separate from data shards).
#[derive(Debug)]
pub struct EgressLruCache {
    conn: Mutex<Connection>,
    max_entries: usize,
    ttl_secs: u64,
}

impl EgressLruCache {
    pub fn open_file(path: &Path, max_entries: usize, ttl_secs: u64) -> Result<Self, LookupError> {
        let conn = Connection::open(path)?;
        Self::init(conn, max_entries, ttl_secs)
    }

    pub fn open_in_memory(max_entries: usize, ttl_secs: u64) -> Result<Self, LookupError> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn, max_entries, ttl_secs)
    }

    fn init(conn: Connection, max_entries: usize, ttl_secs: u64) -> Result<Self, LookupError> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS egress_lru_cache (
                cache_key TEXT PRIMARY KEY,
                host TEXT NOT NULL,
                response_body TEXT NOT NULL,
                created_unix_s INTEGER NOT NULL,
                last_accessed_unix_ms INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_egress_lru_access
                ON egress_lru_cache(last_accessed_unix_ms);",
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
            max_entries: max_entries.max(1),
            ttl_secs,
        })
    }

    pub fn get(&self, key: &str) -> Result<Option<String>, LookupError> {
        let now_s = unix_now_secs() as i64;
        let now_ms = unix_now_millis() as i64;
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let row: Option<(String, i64)> = conn
            .query_row(
                "SELECT response_body, created_unix_s FROM egress_lru_cache WHERE cache_key = ?1",
                params![key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        if let Some((body, created_s)) = row {
            if now_s.saturating_sub(created_s) as u64 > self.ttl_secs {
                conn.execute("DELETE FROM egress_lru_cache WHERE cache_key = ?1", params![key])?;
                return Ok(None);
            }
            conn.execute(
                "UPDATE egress_lru_cache SET last_accessed_unix_ms = ?1 WHERE cache_key = ?2",
                params![now_ms, key],
            )?;
            return Ok(Some(body));
        }
        Ok(None)
    }

    pub fn put(&self, key: &str, host: &str, body: &str) -> Result<(), LookupError> {
        let now_s = unix_now_secs() as i64;
        let now_ms = unix_now_millis() as i64;
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT INTO egress_lru_cache (cache_key, host, response_body, created_unix_s, last_accessed_unix_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(cache_key) DO UPDATE SET
                response_body = excluded.response_body,
                created_unix_s = excluded.created_unix_s,
                last_accessed_unix_ms = excluded.last_accessed_unix_ms",
            params![key, host, body, now_s, now_ms],
        )?;

        // Evict least-recently-used entries if over capacity.
        let count: i64 =
            conn.query_row("SELECT COUNT(*) FROM egress_lru_cache", [], |r| r.get(0))?;
        let max_i64 = self.max_entries as i64;
        if count > max_i64 {
            let excess = count - max_i64;
            conn.execute(
                "DELETE FROM egress_lru_cache WHERE cache_key IN (
                    SELECT cache_key FROM egress_lru_cache
                    ORDER BY last_accessed_unix_ms ASC
                    LIMIT ?1
                )",
                params![excess],
            )?;
        }
        Ok(())
    }

    pub fn len(&self) -> Result<usize, LookupError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let count: i64 =
            conn.query_row("SELECT COUNT(*) FROM egress_lru_cache", [], |r| r.get(0))?;
        Ok(count as usize)
    }

    pub fn is_empty(&self) -> Result<bool, LookupError> {
        Ok(self.len()? == 0)
    }
}

/// Single JSONL record appended to `egress_audit.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressAuditEntry {
    pub timestamp_unix_ms: u128,
    pub privacy_mode: LookupPrivacyMode,
    pub decision: String,
    pub host: String,
    pub url_path: String,
    pub payload_sha256: String,
    pub payload_bytes: usize,
    pub cache_hit: bool,
}

/// Crate-internal helper to check whether a string parses as a valid SMILES graph.
pub(crate) fn is_valid_smiles_graph(input: &str) -> bool {
    parse_smiles_graph(input).is_ok()
}

/// Pluggable transport trait so `StrictOffline` never instantiates any HTTP stack and
/// tests can verify zero-egress and hybrid allowlist behavior deterministically.
pub trait FederatedTransport: std::fmt::Debug + Send + Sync {
    fn fetch_https_json(&self, url: &Url, payload_json: Option<&str>) -> Result<String, LookupError>;

    /// POST `application/x-www-form-urlencoded` body and return JSON response text.
    /// Defaults to [`Self::fetch_https_json`] so existing mock transports remain compatible.
    fn fetch_https_form_json(&self, url: &Url, form_body: &str) -> Result<String, LookupError> {
        self.fetch_https_json(url, Some(form_body))
    }
}

/// Privacy-enforcing gateway for optional federated lookups.
///
/// In [`LookupPrivacyMode::StrictOffline`], `transport` is NEVER held or invoked: every
/// federated request immediately records a `blocked_offline` audit entry and returns
/// [`LookupError::EgressBlockedOffline`].
#[derive(Debug)]
pub struct FederatedGateway {
    mode: LookupPrivacyMode,
    allowlist: FederatedAllowlist,
    rate_limiter: HostRateLimiter,
    cache: Option<EgressLruCache>,
    audit_log_path: Option<PathBuf>,
    audit_lock: Mutex<()>,
    transport: Option<Box<dyn FederatedTransport>>,
}

impl FederatedGateway {
    /// Construct a `StrictOffline` gateway with zero HTTP client/transport instantiated.
    pub fn strict_offline(audit_log_path: Option<PathBuf>) -> Self {
        Self {
            mode: LookupPrivacyMode::StrictOffline,
            allowlist: FederatedAllowlist::default(),
            rate_limiter: HostRateLimiter::new(5, Duration::from_secs(1)),
            cache: None,
            audit_log_path,
            audit_lock: Mutex::new(()),
            transport: None,
        }
    }

    /// Construct an opt-in `KAnonymityAndBlurred` gateway with allowlist, per-host rate limiter,
    /// SQLite LRU cache, and append-only `egress_audit.jsonl`.
    pub fn hybrid_opt_in(
        transport: Box<dyn FederatedTransport>,
        cache: EgressLruCache,
        rate_limiter: HostRateLimiter,
        audit_log_path: Option<PathBuf>,
    ) -> Self {
        Self::with_mode(
            LookupPrivacyMode::KAnonymityAndBlurred,
            transport,
            cache,
            rate_limiter,
            audit_log_path,
        )
    }

    /// Construct an opt-in `FederatedOpenAllowlist` gateway with allowlist, per-host rate limiter,
    /// SQLite LRU cache, and append-only `egress_audit.jsonl`.
    pub fn open_allowlist_opt_in(
        transport: Box<dyn FederatedTransport>,
        cache: EgressLruCache,
        rate_limiter: HostRateLimiter,
        audit_log_path: Option<PathBuf>,
    ) -> Self {
        Self::with_mode(
            LookupPrivacyMode::FederatedOpenAllowlist,
            transport,
            cache,
            rate_limiter,
            audit_log_path,
        )
    }

    /// Construct a gateway with an explicit [`LookupPrivacyMode`].
    /// Passing [`LookupPrivacyMode::StrictOffline`] discards the transport and cache.
    pub fn with_mode(
        mode: LookupPrivacyMode,
        transport: Box<dyn FederatedTransport>,
        cache: EgressLruCache,
        rate_limiter: HostRateLimiter,
        audit_log_path: Option<PathBuf>,
    ) -> Self {
        if mode == LookupPrivacyMode::StrictOffline {
            return Self::strict_offline(audit_log_path);
        }
        Self {
            mode,
            allowlist: FederatedAllowlist::default(),
            rate_limiter,
            cache: Some(cache),
            audit_log_path,
            audit_lock: Mutex::new(()),
            transport: Some(transport),
        }
    }

    pub fn mode(&self) -> LookupPrivacyMode {
        self.mode
    }

    pub fn has_transport_instantiated(&self) -> bool {
        self.transport.is_some()
    }

    /// Executes a federated lookup under this gateway's configured [`LookupPrivacyMode`].
    pub fn execute_federated_json(
        &self,
        raw_url: &str,
        outbound_payload_json: Option<&str>,
    ) -> Result<String, LookupError> {
        self.execute_federated_json_with_mode(self.mode, raw_url, outbound_payload_json)
    }

    /// Executes a federated lookup while recording `request_mode` in `egress_audit.jsonl`.
    /// If either the gateway or `request_mode` is `StrictOffline`, egress is hard-blocked.
    pub fn execute_federated_json_with_mode(
        &self,
        request_mode: LookupPrivacyMode,
        raw_url: &str,
        outbound_payload_json: Option<&str>,
    ) -> Result<String, LookupError> {
        self.execute_federated_internal(request_mode, raw_url, outbound_payload_json, false)
    }

    /// Executes a federated `POST application/x-www-form-urlencoded` lookup through the same
    /// StrictOffline, allowlist, LRU cache, rate limiter, and audit log pipeline.
    pub fn execute_federated_form_json(
        &self,
        raw_url: &str,
        outbound_form_body: &str,
    ) -> Result<String, LookupError> {
        self.execute_federated_form_json_with_mode(self.mode, raw_url, outbound_form_body)
    }

    /// Executes a federated `POST application/x-www-form-urlencoded` lookup while recording
    /// `request_mode` in `egress_audit.jsonl`.
    pub fn execute_federated_form_json_with_mode(
        &self,
        request_mode: LookupPrivacyMode,
        raw_url: &str,
        outbound_form_body: &str,
    ) -> Result<String, LookupError> {
        self.execute_federated_internal(request_mode, raw_url, Some(outbound_form_body), true)
    }

    fn execute_federated_internal(
        &self,
        request_mode: LookupPrivacyMode,
        raw_url: &str,
        outbound_payload: Option<&str>,
        is_form_post: bool,
    ) -> Result<String, LookupError> {
        let payload_bytes = outbound_payload.map_or(0, str::len);
        let payload_sha256 = sha256_hex(outbound_payload.unwrap_or(""));

        // 1. StrictOffline hard block — BEFORE URL parsing, cache, or transport.
        if self.mode == LookupPrivacyMode::StrictOffline
            || request_mode == LookupPrivacyMode::StrictOffline
        {
            self.append_audit(EgressAuditEntry {
                timestamp_unix_ms: unix_now_millis(),
                privacy_mode: LookupPrivacyMode::StrictOffline,
                decision: "blocked_offline".to_string(),
                host: extract_host_best_effort(raw_url),
                url_path: raw_url.to_string(),
                payload_sha256,
                payload_bytes,
                cache_hit: false,
            })?;
            return Err(LookupError::EgressBlockedOffline {
                attempted_url: raw_url.to_string(),
            });
        }

        let effective_mode = request_mode;

        // 2. HTTPS + non-IP + allowlist check.
        let url = match self.allowlist.validate_url(raw_url) {
            Ok(u) => u,
            Err(err) => {
                self.append_audit(EgressAuditEntry {
                    timestamp_unix_ms: unix_now_millis(),
                    privacy_mode: effective_mode,
                    decision: "blocked_policy".to_string(),
                    host: extract_host_best_effort(raw_url),
                    url_path: raw_url.to_string(),
                    payload_sha256,
                    payload_bytes,
                    cache_hit: false,
                })?;
                return Err(err);
            }
        };

        let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
        let cache_key = if is_form_post {
            sha256_hex(&format!(
                "FORM|{}|{}",
                url.as_str(),
                outbound_payload.unwrap_or("")
            ))
        } else {
            sha256_hex(&format!(
                "{}|{}",
                url.as_str(),
                outbound_payload.unwrap_or("")
            ))
        };

        // 3. Check SQLite LRU cache before hitting rate limiter or network.
        if let Some(cache) = &self.cache
            && let Some(cached) = cache.get(&cache_key)?
        {
            self.append_audit(EgressAuditEntry {
                timestamp_unix_ms: unix_now_millis(),
                privacy_mode: effective_mode,
                decision: "cache_hit".to_string(),
                host,
                url_path: url.path().to_string(),
                payload_sha256,
                payload_bytes,
                cache_hit: true,
            })?;
            return Ok(cached);
        }

        // 4. Per-host rate limit check.
        self.rate_limiter.check_and_record(&host)?;

        // 5. Execute via pluggable transport.
        let transport = self
            .transport
            .as_ref()
            .ok_or_else(|| LookupError::EgressBlockedOffline {
                attempted_url: raw_url.to_string(),
            })?;
        let response = if is_form_post {
            transport.fetch_https_form_json(&url, outbound_payload.unwrap_or(""))?
        } else {
            transport.fetch_https_json(&url, outbound_payload)?
        };

        if let Some(cache) = &self.cache {
            cache.put(&cache_key, &host, &response)?;
        }

        self.append_audit(EgressAuditEntry {
            timestamp_unix_ms: unix_now_millis(),
            privacy_mode: effective_mode,
            decision: "allowed".to_string(),
            host,
            url_path: url.path().to_string(),
            payload_sha256,
            payload_bytes,
            cache_hit: false,
        })?;

        Ok(response)
    }

    fn append_audit(&self, entry: EgressAuditEntry) -> Result<(), LookupError> {
        let Some(path) = &self.audit_log_path else {
            return Ok(());
        };
        let _guard = self
            .audit_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(LookupError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!(
                            "refusing to write egress audit log to symlink: {}",
                            path.display()
                        ),
                    )));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(LookupError::Io(e)),
        }

        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            opts.custom_flags(0x20000); // O_NOFOLLOW
            #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
            opts.custom_flags(0x10000); // O_NOFOLLOW
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            opts.custom_flags(0x0100); // O_NOFOLLOW
        }
        let mut file = opts.open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        let line = serde_json::to_string(&entry)?;
        writeln!(file, "{line}")?;
        Ok(())
    }
}

fn extract_host_best_effort(raw_url: &str) -> String {
    Url::parse(raw_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "unparseable".to_string())
}

pub(crate) fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn unix_now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_ring_closure_with_multibyte_utf8_returns_error_not_panic() {
        for bad in ["C%aé", "C%éa", "C%", "C%1", "C%1a", "[é]"] {
            let err = parse_smiles_graph(bad).expect_err(&format!("expected error for '{bad}'"));
            assert!(matches!(err, LookupError::InvalidSmiles { .. }));
        }
    }

    #[test]
    fn smiles_length_and_atom_limits_enforced_and_long_chains_do_not_overflow_stack() {
        let too_many_bytes = "C".repeat(MAX_SMILES_BYTES + 1);
        assert!(matches!(
            parse_smiles_graph(&too_many_bytes),
            Err(LookupError::InvalidSmiles { .. })
        ));

        let too_many_atoms = "C".repeat(MAX_SMILES_ATOMS + 1);
        assert!(matches!(
            parse_smiles_graph(&too_many_atoms),
            Err(LookupError::InvalidSmiles { .. })
        ));

        // 1,800-atom chain fits within limits and serializes via iterative DFS/emit with no stack overflow.
        let long_chain = "C".repeat(1_800);
        let g = parse_smiles_graph(&long_chain).expect("1800-atom chain should parse");
        assert_eq!(g.atoms.len(), 1_800);
        let roundtrip = g.to_smiles();
        let g2 = parse_smiles_graph(&roundtrip).expect("roundtrip long chain should parse");
        assert_eq!(g2.atoms.len(), 1_800);
    }

    #[test]
    fn to_smiles_preserves_double_and_triple_ring_closure_bonds_without_duplication() {
        let g_double = parse_smiles_graph("C=1CCCCC1").expect("parse double ring closure");
        let smi_double = g_double.to_smiles();
        assert_eq!(
            smi_double.matches('=').count(),
            1,
            "expected exactly one '=' bond symbol on ring closure, got '{smi_double}'"
        );
        let g_double_rt = parse_smiles_graph(&smi_double).expect("reparse double ring closure");
        let double_edges = g_double_rt
            .adj
            .iter()
            .flat_map(|nbs| nbs.iter())
            .filter(|(_, bo)| *bo == BondOrder::Double)
            .count();
        assert_eq!(double_edges, 2, "expected 1 undirected double bond (2 half-edges)");

        let g_triple = parse_smiles_graph("C#1CCCCCC1").expect("parse triple ring closure");
        let smi_triple = g_triple.to_smiles();
        assert_eq!(
            smi_triple.matches('#').count(),
            1,
            "expected exactly one '#' bond symbol on ring closure, got '{smi_triple}'"
        );
        let g_triple_rt = parse_smiles_graph(&smi_triple).expect("reparse triple ring closure");
        let triple_edges = g_triple_rt
            .adj
            .iter()
            .flat_map(|nbs| nbs.iter())
            .filter(|(_, bo)| *bo == BondOrder::Triple)
            .count();
        assert_eq!(triple_edges, 2, "expected 1 undirected triple bond (2 half-edges)");
    }

    #[test]
    fn extract_blurred_subgraph_preserves_complete_aromatic_rings_without_merging_biaryl_rings() {
        // Radius 1 from Br on 4-butylbromobenzene reaches only ipso/ortho carbons of benzene,
        // but ring preservation must retain all 6 aromatic ring atoms while stripping the butyl chain.
        let preview = blur_reaction_center("Brc1ccc(CCCC)cc1", "Clc1ccc(CCCC)cc1", 1)
            .expect("blur aryl halide substitution");
        let (lhs, rhs) = split_reaction_smiles(&preview.blurred_reaction_smiles)
            .expect("blurred reaction smiles has >>");
        let g_lhs = parse_smiles_graph(lhs).expect("blurred lhs parses cleanly");
        let g_rhs = parse_smiles_graph(rhs).expect("blurred rhs parses cleanly");

        let lhs_arom = g_lhs.atoms.iter().filter(|a| a.aromatic).count();
        let rhs_arom = g_rhs.atoms.iter().filter(|a| a.aromatic).count();
        assert_eq!(lhs_arom, 6, "full 6-atom aromatic ring must be retained: {lhs}");
        assert_eq!(rhs_arom, 6, "full 6-atom aromatic ring must be retained: {rhs}");
        assert!(lhs.contains("[*]"), "distal butyl chain must be replaced by [*]: {lhs}");

        // Biaryl written without explicit `-` (`c1ccc(c2ccc(CCCC)cc2)cc1`): retaining ring 1 at radius 1
        // must retain all 6 atoms of ring 1 and NOT pull in ring 2 across the non-cycle bridge.
        let biaryl = parse_smiles_graph("Brc1ccc(c2ccc(CCCC)cc2)cc1").expect("parse biaryl");
        let seeds = BTreeSet::from([0usize, 1usize]); // Br + ipso aromatic C of ring 1
        let blurred = biaryl.extract_blurred_subgraph(&seeds);
        let arom_count = blurred.atoms.iter().filter(|a| a.aromatic).count();
        assert_eq!(
            arom_count, 6,
            "ring 1 must stay intact (6 arom atoms) without pulling in ring 2 across bridge: {}",
            blurred.to_smiles()
        );
    }

    #[test]
    fn poisoned_mutexes_recover_without_panicking() {
        use std::sync::Arc;

        let limiter = Arc::new(HostRateLimiter::new(5, Duration::from_secs(60)));
        let limiter_clone = Arc::clone(&limiter);
        let _ = std::thread::spawn(move || {
            let _guard = limiter_clone.buckets.lock().unwrap();
            panic!("intentional poison");
        })
        .join();
        assert!(limiter.check_and_record("api.openalex.org").is_ok());

        let cache = Arc::new(EgressLruCache::open_in_memory(8, 600).expect("cache"));
        let cache_clone = Arc::clone(&cache);
        let _ = std::thread::spawn(move || {
            let _guard = cache_clone.conn.lock().unwrap();
            panic!("intentional poison");
        })
        .join();
        cache
            .put("k1", "api.openalex.org", r#"{"ok":true}"#)
            .expect("put recovers from poison");
        assert_eq!(
            cache.get("k1").expect("get recovers from poison").as_deref(),
            Some(r#"{"ok":true}"#)
        );
        assert_eq!(cache.len().expect("len recovers from poison"), 1);
    }
}

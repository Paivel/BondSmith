//! Opt-in live federated chemistry lookup over BondSmith's hardcoded HTTPS allowlist
//! (`pubchem.ncbi.nlm.nih.gov`, `www.ebi.ac.uk`, `api.openalex.org`).
//!
//! # Privacy & Security Guarantees
//! - **`StrictOffline` (default & forced by `BONDSMITH_ZERO_EGRESS=1`)**: zero HTTP client
//!   instantiation and zero network egress.
//! - **`KAnonymityAndBlurred`**:
//!   - Compound lookups NEVER transmit full InChIKey, SMILES, or name. They transmit ONLY
//!     the 4-character InChIKey prefix (`InChIKey[0..4]`) to EMBL-EBI ChEMBL and perform exact
//!     / connectivity-layer matching strictly locally.
//!   - Reaction lookups NEVER transmit raw reaction SMILES. They transmit ONLY generic
//!     transformation class / blurred functional-group tags to OpenAlex (`CC0` metadata).
//! - **`FederatedOpenAllowlist`**: explicit opt-in for open, non-proprietary queries against
//!   PubChem PUG-REST (~120M+ compounds), EMBL-EBI ChEMBL (~2.5M bioactive molecules), and
//!   OpenAlex (~250M+ peer-reviewed works + ChemRxiv preprints).
//! - All outbound requests pass through [`FederatedGateway`] (HTTPS-only, non-IP, hardcoded
//!   allowlist, per-host rate limiting, SQLite LRU cache, append-only `egress_audit.jsonl`,
//!   redirect policy = none, and 512 KiB response cap).

use std::collections::BTreeSet;
#[cfg(any(feature = "federated-http", test))]
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::compounds::{
    ChemblBioactiveSummary, CompoundLookupQuery, CompoundLookupResponse, ExternalCompoundLink,
};
use crate::license_firewall::{DataLicense, looks_like_cas_rn};
use crate::privacy::{
    FederatedGateway, LookupPrivacyMode, blur_reaction_center, is_valid_smiles_graph,
    k_anonymity_inchikey_prefix, split_reaction_smiles, validate_inchikey,
};
use crate::reactions::{OpenAlexMetaPointer, ReactionLookupQuery, ReactionLookupResponse};

/// Field projection appended to EMBL-EBI ChEMBL `molecule.json` queries so dense k-Anon buckets
/// stay well below the 512 KiB safety cap.
const CHEMBL_MOLECULE_ONLY_FIELDS: &str = "molecule_chembl_id,pref_name,max_phase,molecule_structures__standard_inchi_key,molecule_structures__canonical_smiles,molecule_properties__full_molformula,molecule_properties__full_mwt";

/// Returns `true` if `ip` belongs to a loopback, private (RFC1918), CGNAT (`100.64.0.0/10`),
/// link-local (`169.254.0.0/16`, `fe80::/10`), ULA (`fc00::/7`), unspecified (`0.0.0.0`/`::`),
/// multicast/broadcast/reserved, IPv4-mapped, or NAT64 private IP range.
#[cfg(any(feature = "federated-http", test))]
pub(crate) fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_ipv4(v4),
        IpAddr::V6(v6) => is_forbidden_ipv6(v6),
    }
}

#[cfg(any(feature = "federated-http", test))]
fn is_forbidden_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0 // 0.0.0.0/8 "this network"
        || (a == 100 && (b & 0xC0) == 64) // CGNAT 100.64.0.0/10
        || (a == 192 && b == 0 && c == 0) // IETF protocol assignments 192.0.0.0/24
        || (a == 198 && (b == 18 || b == 19)) // Benchmarking 198.18.0.0/15
        || a >= 240 // Reserved 240.0.0.0/4
}

#[cfg(any(feature = "federated-http", test))]
fn is_forbidden_ipv6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return true;
    }
    let segs = ip.segments();
    // Link-local fe80::/10
    if (segs[0] & 0xFFC0) == 0xFE80 {
        return true;
    }
    // Unique local address (ULA) fc00::/7
    if (segs[0] & 0xFE00) == 0xFC00 {
        return true;
    }
    // Deprecated site-local fec0::/10
    if (segs[0] & 0xFFC0) == 0xFEC0 {
        return true;
    }
    // Documentation 2001:db8::/32
    if segs[0] == 0x2001 && segs[1] == 0x0DB8 {
        return true;
    }
    // IPv4-mapped ::ffff:0:0/96
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_forbidden_ipv4(v4);
    }
    // IPv4-compatible ::/96 (excluding :: and ::1 already handled above)
    if segs[0..6] == [0, 0, 0, 0, 0, 0] {
        let v4 = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xFF) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xFF) as u8,
        );
        return is_forbidden_ipv4(v4);
    }
    // NAT64 well-known prefix 64:ff9b::/96 and local-use 64:ff9b:1::/48
    if segs[0] == 0x0064
        && segs[1] == 0xFF9B
        && (segs[2..6] == [0, 0, 0, 0] || segs[2] == 0x0001)
    {
        let v4 = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xFF) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xFF) as u8,
        );
        return is_forbidden_ipv4(v4);
    }
    false
}

/// Requested privacy / egress mode for live federated enrichment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FederatedQueryMode {
    #[default]
    StrictOffline,
    KAnonymityAndBlurred,
    FederatedOpenAllowlist,
}

impl FederatedQueryMode {
    /// Parse a UI/CLI privacy mode string while strictly enforcing `BONDSMITH_ZERO_EGRESS`.
    pub fn resolve(raw: Option<&str>, zero_egress_locked: bool) -> Self {
        if zero_egress_locked {
            return Self::StrictOffline;
        }
        let Some(s) = raw else {
            return Self::StrictOffline;
        };
        match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "federated_open_allowlist" | "federated" | "allowlist" | "online" => {
                Self::FederatedOpenAllowlist
            }
            "k_anonymity_and_blurred" | "hybrid" | "blurred" | "k_anonymity" => {
                Self::KAnonymityAndBlurred
            }
            _ => Self::StrictOffline,
        }
    }

    pub fn as_lookup_privacy_mode(self) -> LookupPrivacyMode {
        match self {
            Self::StrictOffline => LookupPrivacyMode::StrictOffline,
            Self::KAnonymityAndBlurred => LookupPrivacyMode::KAnonymityAndBlurred,
            Self::FederatedOpenAllowlist => LookupPrivacyMode::FederatedOpenAllowlist,
        }
    }

    pub fn as_label(self) -> &'static str {
        match self {
            Self::StrictOffline => "strict_offline",
            Self::KAnonymityAndBlurred => "k_anonymity_and_blurred",
            Self::FederatedOpenAllowlist => "federated_open_allowlist",
        }
    }
}

/// Live compound record returned by an allowlisted open chemistry API (PubChem or EMBL-EBI ChEMBL).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FederatedCompoundHit {
    pub source: String,
    pub identifier: String,
    pub title: String,
    pub iupac_name: Option<String>,
    pub molecular_formula: Option<String>,
    pub molecular_weight: Option<String>,
    pub canonical_smiles: Option<String>,
    pub inchikey: Option<String>,
    pub max_phase: Option<f64>,
    pub license_badge: String,
    pub url: String,
}

/// Transparent audit summary attached to lookup responses so the UI shows exactly what (if anything)
/// left the machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FederatedLookupSummary {
    pub requested_mode: FederatedQueryMode,
    pub effective_mode: FederatedQueryMode,
    pub live_queried: bool,
    pub sources_queried: Vec<String>,
    pub live_hit_count: usize,
    pub k_anon_prefix_sent: Option<String>,
    pub notes: Vec<String>,
}

/// Custom DNS resolver that pins resolved addresses to public unicast IPs, rejecting
/// loopback, RFC1918, CGNAT, link-local, ULA, unspecified, IPv4-mapped, and NAT64 private IPs
/// to block DNS-rebinding SSRF attacks.
#[cfg(feature = "federated-http")]
#[derive(Debug, Default)]
struct SafeDnsResolver;

#[cfg(feature = "federated-http")]
impl reqwest::dns::Resolve for SafeDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            use std::net::ToSocketAddrs as _;

            let resolved = (host.as_str(), 443u16).to_socket_addrs().map_err(|e| {
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    format!("DNS resolution failed for '{host}': {e}"),
                )) as Box<dyn std::error::Error + Send + Sync>
            })?;

            let mut safe_addrs: Vec<std::net::SocketAddr> = Vec::new();
            for addr in resolved {
                if is_forbidden_ip(addr.ip()) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "DNS resolution for '{host}' returned forbidden non-public IP {}",
                            addr.ip()
                        ),
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
                safe_addrs.push(addr);
            }

            if safe_addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    format!("DNS resolution for '{host}' returned no addresses"),
                )) as Box<dyn std::error::Error + Send + Sync>);
            }

            let iter: reqwest::dns::Addrs = Box::new(safe_addrs.into_iter());
            Ok(iter)
        })
    }
}

/// Blocking HTTPS transport for [`FederatedGateway`] when the `federated-http` feature is enabled.
///
/// Enforces:
/// - Custom SSRF-safe DNS pinning (rejects private, loopback, CGNAT, link-local, ULA, and NAT64 IPs)
/// - No HTTP proxy bypass (`.no_proxy()`)
/// - No HTTP redirects (`Policy::none()`) to prevent redirect-based SSRF off the allowlist
/// - Short connect/request timeouts (`4s` connect, `8s` total)
/// - `512 KiB` hard cap on response body size
#[cfg(feature = "federated-http")]
#[derive(Debug)]
pub struct ReqwestFederatedTransport {
    client: reqwest::blocking::Client,
}

#[cfg(feature = "federated-http")]
impl ReqwestFederatedTransport {
    const MAX_RESPONSE_BYTES: u64 = 512 * 1024;
    const USER_AGENT: &'static str = concat!(
        "BondSmith/",
        env!("CARGO_PKG_VERSION"),
        " (OpenScienceInfra; https://github.com/jameshyojaelee/BondSmith)"
    );

    pub fn new() -> Result<Self, crate::error::LookupError> {
        let client = reqwest::blocking::Client::builder()
            .dns_resolver(std::sync::Arc::new(SafeDnsResolver))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(4))
            .timeout(std::time::Duration::from_secs(8))
            .user_agent(Self::USER_AGENT)
            .build()
            .map_err(|e| crate::error::LookupError::TransportError {
                message: format!("failed initializing HTTPS client: {e}"),
            })?;
        Ok(Self { client })
    }

    fn execute_and_read_capped(
        req: reqwest::blocking::RequestBuilder,
        url: &url::Url,
    ) -> Result<String, crate::error::LookupError> {
        use std::io::Read as _;

        let resp = req
            .send()
            .map_err(|e| crate::error::LookupError::TransportError {
                message: format!(
                    "HTTPS request to {} failed: {e}",
                    url.host_str().unwrap_or("")
                ),
            })?;

        let status = resp.status();
        if !status.is_success() {
            return Err(crate::error::LookupError::TransportError {
                message: format!("HTTP {}", status.as_u16()),
            });
        }

        let mut buf = Vec::with_capacity(8192);
        resp.take(Self::MAX_RESPONSE_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|e| crate::error::LookupError::TransportError {
                message: format!("failed reading HTTPS response: {e}"),
            })?;
        if buf.len() as u64 > Self::MAX_RESPONSE_BYTES {
            return Err(crate::error::LookupError::TransportError {
                message: "federated response exceeded 512 KiB safety cap".to_owned(),
            });
        }

        String::from_utf8(buf).map_err(|e| crate::error::LookupError::TransportError {
            message: format!("federated response was not valid UTF-8: {e}"),
        })
    }
}

#[cfg(feature = "federated-http")]
impl crate::privacy::FederatedTransport for ReqwestFederatedTransport {
    fn fetch_https_json(
        &self,
        url: &url::Url,
        payload_json: Option<&str>,
    ) -> Result<String, crate::error::LookupError> {
        let req = match payload_json {
            Some(body) => self
                .client
                .post(url.as_str())
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::ACCEPT, "application/json")
                .body(body.to_owned()),
            None => self
                .client
                .get(url.as_str())
                .header(reqwest::header::ACCEPT, "application/json"),
        };

        Self::execute_and_read_capped(req, url)
    }

    fn fetch_https_form_json(
        &self,
        url: &url::Url,
        form_body: &str,
    ) -> Result<String, crate::error::LookupError> {
        let req = self
            .client
            .post(url.as_str())
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .header(reqwest::header::ACCEPT, "application/json")
            .body(form_body.to_owned());

        Self::execute_and_read_capped(req, url)
    }
}

/// Percent-encode a single URL path segment or query value (RFC 3986 unreserved characters only).
fn encode_url_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    for b in raw.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char);
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(&mut out, "%{b:02X}");
            }
        }
    }
    out
}

/// Canonical transformation classes allowed for outbound queries in `KAnonymityAndBlurred` mode.
const CANONICAL_TRANSFORMATION_CLASSES: &[&str] = &[
    "alcohol_oxidation",
    "amide_coupling",
    "boc_protect_deprotect",
    "buchwald_hartwig",
    "carbonyl_reduction",
    "cbz_protect_deprotect",
    "chan_lam",
    "cuaac_click",
    "diels_alder",
    "electrophilic_aromatic_halogenation",
    "ester_hydrolysis",
    "fmoc_protect_deprotect",
    "grignard_addition",
    "heck_olefination",
    "mitsunobu",
    "miyaura_borylation",
    "negishi_coupling",
    "nitro_reduction",
    "olefin_metathesis",
    "reductive_amination",
    "silyl_protect_deprotect",
    "snar",
    "sonogashira",
    "stille_coupling",
    "suzuki_miyaura",
    "ullmann_coupling",
    "wittig_hwe",
];

/// Canonical functional-group tags emitted by `detect_fg_tags`.
const CANONICAL_FG_TAGS: &[&str] = &[
    "alcohol",
    "aldehyde",
    "alkene",
    "alkyl_halide",
    "alkyne",
    "amide",
    "amine",
    "aniline_or_arylamine",
    "aryl_br",
    "aryl_cl",
    "aryl_f",
    "aryl_halide",
    "aryl_i",
    "azide",
    "biaryl_bond",
    "boronic_acid_or_ester",
    "carbamate",
    "carboxylic_acid",
    "ester",
    "ketone",
    "nitrile",
    "nitro",
    "organoboron",
    "phenol",
    "silyl_group",
    "sulfonyl_or_triflate",
];

fn normalize_canonical_transformation_class(raw: &str) -> Option<&'static str> {
    if contains_smiles_tokens(raw) {
        return None;
    }
    let norm = raw
        .trim()
        .to_ascii_lowercase()
        .replace([' ', '-'], "_");
    CANONICAL_TRANSFORMATION_CLASSES
        .iter()
        .copied()
        .find(|&c| c == norm)
}

fn is_canonical_fg_tag(raw: &str) -> bool {
    let norm = raw.trim().to_ascii_lowercase();
    CANONICAL_FG_TAGS.contains(&norm.as_str())
}

fn looks_like_smiles_query(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    let has_smiles_marker = trimmed.chars().any(|c| {
        matches!(
            c,
            '=' | '#' | '(' | ')' | '[' | ']' | '/' | '\\' | '@' | '.'
        )
    }) || (trimmed.chars().any(|c| c.is_ascii_digit())
        && trimmed
            .chars()
            .any(|c| matches!(c, 'c' | 'n' | 'o' | 's' | 'C' | 'N' | 'O')));
    has_smiles_marker && is_valid_smiles_graph(trimmed)
}

fn normalize_url_key(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

fn push_normalized_external_link(
    resp: &mut CompoundLookupResponse,
    existing_links: &mut BTreeSet<(String, String)>,
    existing_urls: &mut BTreeSet<String>,
    id_type: &str,
    identifier: String,
    url: String,
) {
    let norm_url = normalize_url_key(&url);
    if existing_links.contains(&(id_type.to_owned(), identifier.clone()))
        || existing_urls.contains(&norm_url)
    {
        return;
    }
    existing_links.insert((id_type.to_owned(), identifier.clone()));
    existing_urls.insert(norm_url);
    resp.external_links.push(ExternalCompoundLink {
        id_type: id_type.to_owned(),
        identifier,
        url,
    });
}

fn extract_chembl_page_meta(body: &str) -> (Option<usize>, bool) {
    let Ok(root) = serde_json::from_str::<Value>(body) else {
        return (None, false);
    };
    let Some(meta) = root.get("page_meta") else {
        return (None, false);
    };
    let total_count = meta
        .get("total_count")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok());
    let has_next = meta
        .get("next")
        .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()));
    (total_count, has_next)
}

/// Enrich a local [`CompoundLookupResponse`] with live opt-in federated results according to `mode`.
///
/// - `StrictOffline`: touches no network and returns immediately.
/// - `KAnonymityAndBlurred`: transmits ONLY `InChIKey[0..4]` to EMBL-EBI ChEMBL and filters locally.
/// - `FederatedOpenAllowlist`: queries PubChem PUG-REST (~120M+ compounds), EMBL-EBI ChEMBL
///   (~2.5M bioactive compounds), and OpenAlex (~250M+ papers).
pub fn enrich_compound_with_federated(
    gateway: &FederatedGateway,
    mode: FederatedQueryMode,
    query: &CompoundLookupQuery,
    resp: &mut CompoundLookupResponse,
) {
    let effective = if gateway.mode() == LookupPrivacyMode::StrictOffline {
        FederatedQueryMode::StrictOffline
    } else {
        mode
    };
    let effective_lookup_mode = effective.as_lookup_privacy_mode();

    let mut summary = FederatedLookupSummary {
        requested_mode: mode,
        effective_mode: effective,
        live_queried: false,
        sources_queried: Vec::new(),
        live_hit_count: 0,
        k_anon_prefix_sent: None,
        notes: Vec::new(),
    };

    resp.privacy_mode_used = effective_lookup_mode;
    resp.effective_privacy_mode = Some(effective.as_label().to_owned());

    if effective == FederatedQueryMode::StrictOffline {
        resp.federated_audit = Some(summary);
        return;
    }

    let mut existing_links: BTreeSet<(String, String)> = resp
        .external_links
        .iter()
        .map(|l| (l.id_type.clone(), l.identifier.clone()))
        .collect();
    let mut existing_urls: BTreeSet<String> = resp
        .external_links
        .iter()
        .map(|l| normalize_url_key(&l.url))
        .collect();
    let mut seen_dois: BTreeSet<String> = resp
        .federated_literature
        .iter()
        .map(|p| p.doi.to_ascii_lowercase())
        .collect();

    match effective {
        FederatedQueryMode::StrictOffline => {}
        FederatedQueryMode::KAnonymityAndBlurred => {
            if !query.include_chembl_share_alike {
                summary.notes.push(
                    "EMBL-EBI ChEMBL k-Anon [0..4] lookup skipped because include_chembl_share_alike=false."
                        .to_owned(),
                );
                resp.federated_audit = Some(summary);
                return;
            }

            let candidate_ik = query
                .inchikey
                .as_deref()
                .and_then(|s| validate_inchikey(s).ok())
                .or_else(|| {
                    resp.query_inchikey
                        .as_deref()
                        .and_then(|s| validate_inchikey(s).ok())
                });

            let Some(ik) = candidate_ik else {
                summary.notes.push(
                    "k-Anon [0..4] requires a 27-char InChIKey (or local shard match); raw name/SMILES was NOT sent online."
                        .to_owned(),
                );
                resp.federated_audit = Some(summary);
                return;
            };

            let Ok(k_anon) = k_anonymity_inchikey_prefix(&ik) else {
                resp.federated_audit = Some(summary);
                return;
            };

            summary.k_anon_prefix_sent = Some(k_anon.prefix_4.clone());
            summary
                .sources_queried
                .push("EMBL-EBI ChEMBL (k-Anon [0..4])".to_owned());

            const MAX_K_ANON_PAGES: usize = 3;
            const PAGE_LIMIT: usize = 50;
            let mut matched = Vec::new();
            let mut fetched_total = 0usize;
            let mut reported_total: Option<usize> = None;
            let mut truncated = false;
            let mut any_page_ok = false;

            for page_idx in 0..MAX_K_ANON_PAGES {
                let url = if page_idx == 0 {
                    format!(
                        "https://www.ebi.ac.uk/chembl/api/data/molecule.json?molecule_structures__standard_inchi_key__istartswith={}&limit={PAGE_LIMIT}&only={CHEMBL_MOLECULE_ONLY_FIELDS}",
                        encode_url_component(&k_anon.prefix_4)
                    )
                } else {
                    let offset = page_idx * PAGE_LIMIT;
                    format!(
                        "https://www.ebi.ac.uk/chembl/api/data/molecule.json?molecule_structures__standard_inchi_key__istartswith={}&limit={PAGE_LIMIT}&offset={offset}&only={CHEMBL_MOLECULE_ONLY_FIELDS}",
                        encode_url_component(&k_anon.prefix_4)
                    )
                };

                match gateway.execute_federated_json_with_mode(effective_lookup_mode, &url, None) {
                    Ok(body) => {
                        any_page_ok = true;
                        let (total_count, has_next) = extract_chembl_page_meta(&body);
                        if total_count.is_some() {
                            reported_total = total_count;
                        }
                        let hits = parse_chembl_molecules(&body, "ChEMBL Live (k-Anon [0..4])");
                        let page_len = hits.len();
                        fetched_total += page_len;
                        matched.extend(hits.into_iter().filter(|h| {
                            h.inchikey.as_deref().is_some_and(|cand| {
                                k_anon.matches_local_candidate(
                                    cand,
                                    query.include_connectivity_layer_matches,
                                )
                            })
                        }));

                        if !has_next || page_len == 0 {
                            break;
                        }
                        if page_idx + 1 == MAX_K_ANON_PAGES
                            && (has_next
                                || reported_total.is_some_and(|tc| tc > fetched_total))
                        {
                            truncated = true;
                        }
                    }
                    Err(err) => {
                        if !any_page_ok {
                            summary
                                .notes
                                .push(format!("EMBL-EBI ChEMBL k-Anon lookup unavailable: {err}"));
                        } else {
                            truncated = true;
                            summary.notes.push(format!(
                                "EMBL-EBI ChEMBL k-Anon pagination stopped after {fetched_total} records: {err}"
                            ));
                        }
                        break;
                    }
                }
            }

            if truncated {
                let total_label = reported_total
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "unknown".to_owned());
                summary.notes.push(format!(
                    "ChEMBL k-Anon bucket [{}] was truncated after {} records (total_count={}); results may be incomplete.",
                    k_anon.prefix_4, fetched_total, total_label
                ));
            }

            if any_page_ok {
                if matched.is_empty() {
                    summary.notes.push(format!(
                        "Checked EMBL-EBI ChEMBL k-Anon bucket [{}] locally: 0 exact/connectivity matches.",
                        k_anon.prefix_4
                    ));
                } else {
                    for hit in matched {
                        merge_chembl_hit(
                            hit,
                            resp,
                            &mut existing_links,
                            &mut existing_urls,
                            &mut summary,
                        );
                    }
                }
            }
        }
        FederatedQueryMode::FederatedOpenAllowlist => {
            if query
                .name
                .as_deref()
                .map(str::trim)
                .is_some_and(looks_like_cas_rn)
            {
                summary.notes.push(
                    "CAS Registry Number queries are rejected by the License Firewall; query by InChIKey, SMILES, PubChem CID, ChEMBL ID, or compound name instead."
                        .to_owned(),
                );
            }

            let name_clean = query
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !looks_like_cas_rn(s));

            // 1) PubChem PUG-REST (~120M+ public-domain compounds)
            let pubchem_target = query
                .inchikey
                .as_deref()
                .and_then(|s| validate_inchikey(s).ok())
                .map(|ik| ("inchikey", ik))
                .or_else(|| {
                    resp.query_inchikey
                        .as_deref()
                        .and_then(|s| validate_inchikey(s).ok())
                        .map(|ik| ("inchikey", ik))
                })
                .or_else(|| {
                    query
                        .smiles
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| ("smiles", s.to_owned()))
                })
                .or_else(|| {
                    name_clean.map(|s| {
                        if looks_like_smiles_query(s) {
                            ("smiles", s.to_owned())
                        } else {
                            ("name", s.to_owned())
                        }
                    })
                });

            let mut resolved_title_for_lit: Option<String> = name_clean
                .filter(|s| !looks_like_smiles_query(s))
                .map(str::to_owned);

            let pubchem_smiles_post_url = "https://pubchem.ncbi.nlm.nih.gov/rest/pug/compound/smiles/property/MolecularFormula,MolecularWeight,CanonicalSMILES,ConnectivitySMILES,InChIKey,IUPACName,Title/JSON";

            if let Some((kind, value)) = pubchem_target {
                summary.sources_queried.push("PubChem (120M+)".to_owned());
                let pubchem_resp = if kind == "smiles" {
                    let form_body = format!("smiles={}", encode_url_component(&value));
                    gateway.execute_federated_form_json_with_mode(
                        effective_lookup_mode,
                        pubchem_smiles_post_url,
                        &form_body,
                    )
                } else {
                    let pubchem_url = format!(
                        "https://pubchem.ncbi.nlm.nih.gov/rest/pug/compound/{kind}/{}/property/MolecularFormula,MolecularWeight,CanonicalSMILES,ConnectivitySMILES,InChIKey,IUPACName,Title/JSON",
                        encode_url_component(&value)
                    );
                    gateway.execute_federated_json_with_mode(
                        effective_lookup_mode,
                        &pubchem_url,
                        None,
                    )
                };

                let final_hits = match pubchem_resp {
                    Ok(body) => {
                        let parsed = parse_pubchem_properties(&body);
                        if parsed.is_empty()
                            && kind == "name"
                            && is_valid_smiles_graph(&value)
                        {
                            let form_body = format!("smiles={}", encode_url_component(&value));
                            gateway
                                .execute_federated_form_json_with_mode(
                                    effective_lookup_mode,
                                    pubchem_smiles_post_url,
                                    &form_body,
                                )
                                .map(|b| parse_pubchem_properties(&b))
                        } else {
                            Ok(parsed)
                        }
                    }
                    Err(err) => {
                        if kind == "name" && is_valid_smiles_graph(&value) {
                            let form_body = format!("smiles={}", encode_url_component(&value));
                            match gateway.execute_federated_form_json_with_mode(
                                effective_lookup_mode,
                                pubchem_smiles_post_url,
                                &form_body,
                            ) {
                                Ok(body) => Ok(parse_pubchem_properties(&body)),
                                Err(_) => Err(err),
                            }
                        } else {
                            Err(err)
                        }
                    }
                };

                match final_hits {
                    Ok(hits) => {
                        for hit in hits {
                            if resolved_title_for_lit.is_none() && !hit.title.is_empty() {
                                resolved_title_for_lit = Some(hit.title.clone());
                            }
                            if resp.query_inchikey.is_none()
                                && let Some(ref ik) = hit.inchikey
                                && let Ok(norm) = validate_inchikey(ik)
                            {
                                resp.connectivity_layer = norm.get(0..14).map(str::to_owned);
                                resp.query_inchikey = Some(norm);
                            }
                            let cid = hit
                                .identifier
                                .strip_prefix("CID ")
                                .unwrap_or(&hit.identifier)
                                .trim()
                                .to_owned();
                            push_normalized_external_link(
                                resp,
                                &mut existing_links,
                                &mut existing_urls,
                                "PubChem CID",
                                cid,
                                hit.url.clone(),
                            );
                            summary.live_hit_count += 1;
                            resp.federated_compounds.push(hit);
                        }
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        if !msg.contains("HTTP 404") {
                            summary.notes.push(format!("PubChem lookup unavailable: {msg}"));
                        }
                    }
                }
            }

            // 2) EMBL-EBI ChEMBL (~2.5M bioactive compounds; gated by ShareAlike opt-in)
            if query.include_chembl_share_alike {
                let chembl_url = resp
                    .query_inchikey
                    .as_deref()
                    .and_then(|s| validate_inchikey(s).ok())
                    .map(|ik| {
                        format!(
                            "https://www.ebi.ac.uk/chembl/api/data/molecule.json?molecule_structures__standard_inchi_key={}&limit=2&only={CHEMBL_MOLECULE_ONLY_FIELDS}",
                            encode_url_component(&ik)
                        )
                    })
                    .or_else(|| {
                        resolved_title_for_lit.as_deref().map(|nm| {
                            format!(
                                "https://www.ebi.ac.uk/chembl/api/data/molecule.json?pref_name__iexact={}&limit=2&only={CHEMBL_MOLECULE_ONLY_FIELDS}",
                                encode_url_component(nm)
                            )
                        })
                    });

                if let Some(url) = chembl_url {
                    summary.sources_queried.push("EMBL-EBI ChEMBL (2.5M)".to_owned());
                    match gateway.execute_federated_json_with_mode(
                        effective_lookup_mode,
                        &url,
                        None,
                    ) {
                        Ok(body) => {
                            let expected_ik = resp.query_inchikey.clone();
                            for hit in parse_chembl_molecules(&body, "ChEMBL Live") {
                                if let (Some(exp), Some(cand)) =
                                    (expected_ik.as_deref(), hit.inchikey.as_deref())
                                    && exp != cand
                                    && (!query.include_connectivity_layer_matches
                                        || exp.get(0..14).is_none()
                                        || exp.get(0..14) != cand.get(0..14))
                                {
                                    continue;
                                }
                                if resolved_title_for_lit.is_none() && !hit.title.is_empty() {
                                    resolved_title_for_lit = Some(hit.title.clone());
                                }
                                merge_chembl_hit(
                                    hit,
                                    resp,
                                    &mut existing_links,
                                    &mut existing_urls,
                                    &mut summary,
                                );
                            }
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            if !msg.contains("HTTP 404") {
                                summary
                                    .notes
                                    .push(format!("EMBL-EBI ChEMBL lookup unavailable: {msg}"));
                            }
                        }
                    }
                }
            } else {
                summary.notes.push(
                    "EMBL-EBI ChEMBL lookup skipped because include_chembl_share_alike=false."
                        .to_owned(),
                );
            }

            // 3) OpenAlex (~250M+ peer-reviewed works, CC0 metadata)
            if let Some(search_name) = resolved_title_for_lit
                .as_deref()
                .map(str::trim)
                .filter(|s| s.len() >= 3 && s.len() <= 120)
            {
                summary.sources_queried.push("OpenAlex (250M+)".to_owned());
                let oa_url = format!(
                    "https://api.openalex.org/works?search={}&filter=has_doi:true&per-page=4&sort=cited_by_count:desc",
                    encode_url_component(search_name)
                );
                match gateway.execute_federated_json_with_mode(
                    effective_lookup_mode,
                    &oa_url,
                    None,
                ) {
                    Ok(body) => {
                        for ptr in parse_openalex_works(
                            &body,
                            "compound_literature",
                            "openalex_live",
                            "OpenAlex Live (CC0)",
                        ) {
                            if seen_dois.insert(ptr.doi.to_ascii_lowercase()) {
                                summary.live_hit_count += 1;
                                resp.federated_literature.push(ptr);
                            }
                        }
                    }
                    Err(err) => {
                        summary
                            .notes
                            .push(format!("OpenAlex literature lookup unavailable: {err}"));
                    }
                }
            }
        }
    }

    summary.live_queried = !summary.sources_queried.is_empty();
    resp.external_links.sort();
    resp.external_links.dedup();
    let mut final_urls = BTreeSet::new();
    resp.external_links
        .retain(|l| final_urls.insert(normalize_url_key(&l.url)));
    resp.federated_audit = Some(summary);
}

/// Returns `true` if `raw` contains reaction arrows (`>`), SMILES bracket/bond/branch/chirality/
/// stereo tokens (`[`, `]`, `=`, `#`, `(`, `)`, `@`, `/`, `\`), `%NN` ring closures, or paired
/// SMILES ring-closure digits (e.g. `c1ccccc1`), so raw chemical structures are NEVER leaked into
/// OpenAlex/ChemRxiv queries.
fn contains_smiles_tokens(raw: &str) -> bool {
    if raw.contains('>')
        || raw.contains('[')
        || raw.contains(']')
        || raw.contains('=')
        || raw.contains('#')
        || raw.contains('(')
        || raw.contains(')')
        || raw.contains('@')
        || raw.contains('/')
        || raw.contains('\\')
    {
        return true;
    }
    let bytes = raw.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_digit()
            && bytes[i + 2].is_ascii_digit()
        {
            return true;
        }
    }
    // Detect paired SMILES ring-closure digits attached to organic/aromatic atom tokens (e.g. c1...c1, C1...N1).
    let mut ring_digit_counts = [0u8; 10];
    for i in 1..bytes.len() {
        if bytes[i].is_ascii_digit() && bytes[i] != b'0' {
            let prev = bytes[i - 1];
            let is_smiles_atom_prev = matches!(
                prev,
                b'b' | b'c' | b'n' | b'o' | b'p' | b's' | b'B' | b'C' | b'N' | b'O' | b'P' | b'S'
            );
            if is_smiles_atom_prev {
                let d = (bytes[i] - b'0') as usize;
                ring_digit_counts[d] = ring_digit_counts[d].saturating_add(1);
                if ring_digit_counts[d] >= 2 {
                    return true;
                }
            }
        }
    }
    false
}

/// Enrich a local [`ReactionLookupResponse`] with live opt-in OpenAlex peer-reviewed methodology
/// papers and ChemRxiv preprints (`CC0` metadata only; zero paywalled full-text).
pub fn enrich_reactions_with_federated(
    gateway: &FederatedGateway,
    mode: FederatedQueryMode,
    query: &ReactionLookupQuery,
    resp: &mut ReactionLookupResponse,
) {
    let effective = if gateway.mode() == LookupPrivacyMode::StrictOffline {
        FederatedQueryMode::StrictOffline
    } else {
        mode
    };
    let effective_lookup_mode = effective.as_lookup_privacy_mode();

    let mut summary = FederatedLookupSummary {
        requested_mode: mode,
        effective_mode: effective,
        live_queried: false,
        sources_queried: Vec::new(),
        live_hit_count: 0,
        k_anon_prefix_sent: None,
        notes: Vec::new(),
    };

    resp.privacy_mode_used = effective_lookup_mode;
    resp.effective_privacy_mode = Some(effective.as_label().to_owned());

    if effective == FederatedQueryMode::StrictOffline {
        resp.federated_audit = Some(summary);
        return;
    }

    // Build a safe transformation search term (NEVER transmit raw reaction SMILES or SMILES tokens
    // in any mode; in `KAnonymityAndBlurred`, NEVER transmit arbitrary free-text `transformation_class`).
    let mut blocked_non_canonical = false;
    let from_query_class = match query.transformation_class.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => {
            if contains_smiles_tokens(raw) {
                blocked_non_canonical = true;
                None
            } else if effective == FederatedQueryMode::KAnonymityAndBlurred {
                if let Some(canonical) = normalize_canonical_transformation_class(raw) {
                    Some(canonical.replace('_', " "))
                } else {
                    blocked_non_canonical = true;
                    None
                }
            } else {
                Some(raw.replace('_', " "))
            }
        }
        _ => None,
    };

    let raw_term = from_query_class
        .or_else(|| {
            resp.clusters
                .first()
                .map(|c| c.transformation_class.trim())
                .filter(|s| !s.is_empty() && !contains_smiles_tokens(s))
                .map(|s| s.replace('_', " "))
        })
        .or_else(|| {
            let mut tags: Vec<String> = query
                .reactant_fg_tags
                .iter()
                .chain(query.product_fg_tags.iter())
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| {
                    !s.is_empty()
                        && !contains_smiles_tokens(s)
                        && (effective != FederatedQueryMode::KAnonymityAndBlurred
                            || is_canonical_fg_tag(s))
                })
                .collect();

            if tags.is_empty() {
                for raw_rxn in [&query.blurred_center_smiles, &query.reaction_smiles]
                    .into_iter()
                    .flatten()
                {
                    if let Some((lhs, rhs)) = split_reaction_smiles(raw_rxn)
                        && let Ok(preview) = blur_reaction_center(lhs, rhs, 2)
                    {
                        tags.extend(
                            preview
                                .reactive_center_tags
                                .into_iter()
                                .filter(|t| is_canonical_fg_tag(t)),
                        );
                    }
                }
            }

            tags.sort();
            tags.dedup();
            tags.truncate(4);
            if tags.is_empty() {
                None
            } else {
                Some(tags.join(" ").replace('_', " "))
            }
        });

    let Some(term) = raw_term.filter(|s| !s.trim().is_empty()) else {
        if blocked_non_canonical {
            summary.notes.push(
                "Privacy guard blocked non-canonical free-text or SMILES query from outbound transmission; match a canonical transformation class or blurred FG tags first."
                    .to_owned(),
            );
        } else {
            summary.notes.push(
                "Provide a safe transformation name, functional-group tags, or reaction SMILES with detectable reactive groups for live OpenAlex/ChemRxiv literature search."
                    .to_owned(),
            );
        }
        resp.federated_audit = Some(summary);
        return;
    };

    let class_tag = resp
        .clusters
        .first()
        .map(|c| c.transformation_class.clone())
        .unwrap_or_else(|| term.to_ascii_lowercase().replace(' ', "_"));

    let mut seen_dois: BTreeSet<String> = resp
        .secondary_literature_strip
        .iter()
        .map(|p| p.doi.to_ascii_lowercase())
        .collect();

    if effective == FederatedQueryMode::KAnonymityAndBlurred {
        summary.notes.push(format!(
            "Privacy blur active: sent only generic reaction class `{term}` (0 scaffold atoms transmitted)."
        ));
    }

    // 1) OpenAlex peer-reviewed synthetic methodology papers
    summary
        .sources_queried
        .push("OpenAlex Methodology (CC0)".to_owned());
    let mut live_ptrs = Vec::new();
    let oa_url = format!(
        "https://api.openalex.org/works?search={}&filter=has_doi:true&per-page=5&sort=cited_by_count:desc",
        encode_url_component(&format!("{term} organic synthesis"))
    );
    match gateway.execute_federated_json_with_mode(effective_lookup_mode, &oa_url, None) {
        Ok(body) => {
            for ptr in parse_openalex_works(
                &body,
                &class_tag,
                "openalex_live",
                "OpenAlex Live (CC0)",
            ) {
                if seen_dois.insert(ptr.doi.to_ascii_lowercase()) {
                    summary.live_hit_count += 1;
                    live_ptrs.push(ptr);
                }
            }
        }
        Err(err) => {
            summary
                .notes
                .push(format!("OpenAlex methodology lookup unavailable: {err}"));
        }
    }

    // 2) ChemRxiv preprints (OpenAlex ChemRxiv source S4393918830)
    summary
        .sources_queried
        .push("ChemRxiv Preprints (via OpenAlex)".to_owned());
    let cx_url = format!(
        "https://api.openalex.org/works?search={}&filter=has_doi:true,primary_location.source.id:S4393918830&per-page=3&sort=publication_year:desc",
        encode_url_component(&term)
    );
    match gateway.execute_federated_json_with_mode(effective_lookup_mode, &cx_url, None) {
        Ok(body) => {
            for ptr in parse_openalex_works(
                &body,
                &class_tag,
                "chemrxiv_live",
                "ChemRxiv Preprint (Live)",
            ) {
                if seen_dois.insert(ptr.doi.to_ascii_lowercase()) {
                    summary.live_hit_count += 1;
                    live_ptrs.push(ptr);
                }
            }
        }
        Err(err) => {
            summary
                .notes
                .push(format!("ChemRxiv preprint lookup unavailable: {err}"));
        }
    }

    if !live_ptrs.is_empty() {
        live_ptrs.append(&mut resp.secondary_literature_strip);
        resp.secondary_literature_strip = live_ptrs;
    }

    summary.live_queried = !summary.sources_queried.is_empty();
    resp.federated_audit = Some(summary);
}

fn merge_chembl_hit(
    hit: FederatedCompoundHit,
    resp: &mut CompoundLookupResponse,
    existing_links: &mut BTreeSet<(String, String)>,
    existing_urls: &mut BTreeSet<String>,
    summary: &mut FederatedLookupSummary,
) {
    if resp.query_inchikey.is_none()
        && let Some(ref ik) = hit.inchikey
        && let Ok(norm) = validate_inchikey(ik)
    {
        resp.connectivity_layer = norm.get(0..14).map(str::to_owned);
        resp.query_inchikey = Some(norm);
    }

    push_normalized_external_link(
        resp,
        existing_links,
        existing_urls,
        "ChEMBL ID",
        hit.identifier.trim().to_ascii_uppercase(),
        hit.url.clone(),
    );

    if resp.chembl_summary.is_none() {
        resp.chembl_summary = Some(ChemblBioactiveSummary {
            chembl_id: hit.identifier.clone(),
            inchikey: hit
                .inchikey
                .clone()
                .or_else(|| resp.query_inchikey.clone())
                .unwrap_or_default(),
            preferred_name: hit.title.clone(),
            max_phase: hit.max_phase.unwrap_or(0.0),
            target_count: 0,
            bioactivity_count: 0,
            top_target_summary: "Resolved live from EMBL-EBI ChEMBL REST API (isolated CC BY-SA 3.0)."
                .to_owned(),
            pubchem_cid: None,
            license: DataLicense::CcBySa3,
            license_badge: "ChEMBL Live · CC BY-SA 3.0".to_owned(),
            attribution_tasl:
                "ChEMBL Database (EMBL-EBI, CC BY-SA 3.0); https://www.ebi.ac.uk/chembl/"
                    .to_owned(),
        });
    }

    summary.live_hit_count += 1;
    resp.federated_compounds.push(hit);
}

/// Parse PubChem PUG-REST `/property/.../JSON` response into [`FederatedCompoundHit`] entries.
pub fn parse_pubchem_properties(body: &str) -> Vec<FederatedCompoundHit> {
    let Ok(root) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let Some(props) = root
        .get("PropertyTable")
        .and_then(|pt| pt.get("Properties"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for item in props.iter().take(4) {
        let Some(cid) = item.get("CID").and_then(Value::as_u64) else {
            continue;
        };
        let title = item
            .get("Title")
            .and_then(Value::as_str)
            .or_else(|| item.get("IUPACName").and_then(Value::as_str))
            .unwrap_or("PubChem Compound")
            .trim()
            .to_owned();
        let iupac_name = item
            .get("IUPACName")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let molecular_formula = item
            .get("MolecularFormula")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let molecular_weight = item
            .get("MolecularWeight")
            .and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_f64().map(|n| format!("{n:.2}")))
            })
            .filter(|s| !s.is_empty());
        let canonical_smiles = item
            .get("CanonicalSMILES")
            .or_else(|| item.get("ConnectivitySMILES"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let inchikey = item
            .get("InChIKey")
            .and_then(Value::as_str)
            .and_then(|s| validate_inchikey(s).ok());

        out.push(FederatedCompoundHit {
            source: "PubChem Live".to_owned(),
            identifier: format!("CID {cid}"),
            title,
            iupac_name,
            molecular_formula,
            molecular_weight,
            canonical_smiles,
            inchikey,
            max_phase: None,
            license_badge: "Public Domain (PubChem)".to_owned(),
            url: format!("https://pubchem.ncbi.nlm.nih.gov/compound/{cid}"),
        });
    }
    out
}

/// Parse EMBL-EBI ChEMBL `/molecule.json` response into [`FederatedCompoundHit`] entries.
pub fn parse_chembl_molecules(body: &str, source_label: &str) -> Vec<FederatedCompoundHit> {
    let Ok(root) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let Some(mols) = root.get("molecules").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for m in mols {
        let Some(chembl_id) = m.get("molecule_chembl_id").and_then(Value::as_str) else {
            continue;
        };
        let structs = m.get("molecule_structures");
        let inchikey = structs
            .and_then(|s| s.get("standard_inchi_key"))
            .and_then(Value::as_str)
            .and_then(|s| validate_inchikey(s).ok());
        let canonical_smiles = structs
            .and_then(|s| s.get("canonical_smiles"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let props = m.get("molecule_properties");
        let molecular_formula = props
            .and_then(|p| p.get("full_molformula"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let molecular_weight = props
            .and_then(|p| p.get("full_mwt"))
            .and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_f64().map(|n| format!("{n:.2}")))
            })
            .filter(|s| !s.is_empty());
        let max_phase = m.get("max_phase").and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        });
        let title = m
            .get("pref_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(chembl_id)
            .to_owned();

        out.push(FederatedCompoundHit {
            source: source_label.to_owned(),
            identifier: chembl_id.to_owned(),
            title,
            iupac_name: None,
            molecular_formula,
            molecular_weight,
            canonical_smiles,
            inchikey,
            max_phase,
            license_badge: "CC BY-SA 3.0 (ChEMBL)".to_owned(),
            url: format!("https://www.ebi.ac.uk/chembl/compound_report_card/{chembl_id}/"),
        });
    }
    out
}

/// Parse OpenAlex `/works` response into [`OpenAlexMetaPointer`] entries (`CC0` metadata only).
pub fn parse_openalex_works(
    body: &str,
    transformation_class: &str,
    source_kind: &str,
    badge: &str,
) -> Vec<OpenAlexMetaPointer> {
    let Ok(root) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let Some(results) = root.get("results").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for item in results.iter().take(6) {
        let Some(raw_doi) = item.get("doi").and_then(Value::as_str) else {
            continue;
        };
        let doi = raw_doi
            .trim()
            .trim_start_matches("https://doi.org/")
            .trim_start_matches("http://doi.org/")
            .trim()
            .to_owned();
        if doi.is_empty() {
            continue;
        }
        let Some(title) = item
            .get("title")
            .or_else(|| item.get("display_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let year = item
            .get("publication_year")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32;
        let journal = item
            .get("primary_location")
            .and_then(|l| l.get("source"))
            .and_then(|s| s.get("display_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("OpenAlex Indexed")
            .to_owned();

        out.push(OpenAlexMetaPointer {
            doi: doi.clone(),
            title: title.to_owned(),
            journal,
            year,
            transformation_class: transformation_class.to_owned(),
            source_kind: source_kind.to_owned(),
            badge: badge.to_owned(),
            external_url: format!("https://doi.org/{doi}"),
            license: DataLicense::Cc0,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compounds::{CompoundLookupQuery, NoveltyStatus};
    use crate::error::LookupError;
    use crate::privacy::{EgressLruCache, FederatedTransport, HostRateLimiter};
    use std::sync::Mutex;
    use std::time::Duration;
    use url::Url;

    #[derive(Debug)]
    struct MockTransport {
        seen_urls: Mutex<Vec<String>>,
        seen_form_bodies: Mutex<Vec<(String, String)>>,
    }

    impl MockTransport {
        fn new() -> Self {
            Self {
                seen_urls: Mutex::new(Vec::new()),
                seen_form_bodies: Mutex::new(Vec::new()),
            }
        }
    }

    impl FederatedTransport for MockTransport {
        fn fetch_https_json(
            &self,
            url: &Url,
            _payload_json: Option<&str>,
        ) -> Result<String, LookupError> {
            self.seen_urls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(url.as_str().to_owned());
            let host = url.host_str().unwrap_or("");
            if host == "pubchem.ncbi.nlm.nih.gov" {
                Ok(r#"{"PropertyTable":{"Properties":[{"CID":2244,"MolecularFormula":"C9H8O4","MolecularWeight":"180.16","ConnectivitySMILES":"CC(=O)OC1=CC=CC=C1C(=O)O","InChIKey":"BSYNRYMUTXBXSQ-UHFFFAOYSA-N","IUPACName":"2-acetyloxybenzoic acid","Title":"Aspirin"}]}}"#.to_owned())
            } else if host == "www.ebi.ac.uk" {
                Ok(r#"{"molecules":[{"molecule_chembl_id":"CHEMBL25","pref_name":"ASPIRIN","max_phase":"4.0","molecule_structures":{"standard_inchi_key":"BSYNRYMUTXBXSQ-UHFFFAOYSA-N","canonical_smiles":"CC(=O)Oc1ccccc1C(=O)O"},"molecule_properties":{"full_molformula":"C9H8O4","full_mwt":"180.16"}},{"molecule_chembl_id":"CHEMBL999999","pref_name":"UNRELATED_DECAY","max_phase":"0.0","molecule_structures":{"standard_inchi_key":"BSYNZZZZZZZZZZ-UHFFFAOYSA-N"}}]}"#.to_owned())
            } else {
                Ok(r#"{"results":[{"doi":"https://doi.org/10.1021/cr00039a007","title":"Palladium-Catalyzed Cross-Coupling","publication_year":1995,"primary_location":{"source":{"display_name":"Chemical Reviews"}}}]}"#.to_owned())
            }
        }

        fn fetch_https_form_json(&self, url: &Url, form_body: &str) -> Result<String, LookupError> {
            self.seen_form_bodies
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((url.as_str().to_owned(), form_body.to_owned()));
            self.fetch_https_json(url, Some(form_body))
        }
    }

    fn blank_compound_resp() -> CompoundLookupResponse {
        CompoundLookupResponse {
            query_inchikey: None,
            connectivity_layer: None,
            exact_match: false,
            novelty_status: NoveltyStatus::NoLocalPriorArtFound,
            patent_family_count: 0,
            earliest_priority_year: None,
            surechembl_hits: Vec::new(),
            uspto_reaction_count: 0,
            chembl_summary: None,
            byoc_hits: Vec::new(),
            external_links: Vec::new(),
            privacy_mode_used: LookupPrivacyMode::StrictOffline,
            effective_privacy_mode: None,
            federated_compounds: Vec::new(),
            federated_literature: Vec::new(),
            federated_audit: None,
        }
    }

    #[test]
    fn strict_offline_never_invokes_federated_transport() {
        let gw = FederatedGateway::strict_offline(None);
        let q = CompoundLookupQuery {
            name: Some("Aspirin".to_owned()),
            ..Default::default()
        };
        let mut resp = blank_compound_resp();
        enrich_compound_with_federated(&gw, FederatedQueryMode::FederatedOpenAllowlist, &q, &mut resp);
        assert!(resp.federated_compounds.is_empty());
        assert_eq!(
            resp.federated_audit.as_ref().map(|a| a.live_queried),
            Some(false)
        );
    }

    #[test]
    fn k_anon_transmits_only_4_char_prefix_and_filters_locally() {
        let gw = FederatedGateway::hybrid_opt_in(
            Box::new(MockTransport::new()),
            EgressLruCache::open_in_memory(32, 600).expect("cache"),
            HostRateLimiter::new(20, Duration::from_secs(1)),
            None,
        );
        let q = CompoundLookupQuery {
            inchikey: Some("BSYNRYMUTXBXSQ-UHFFFAOYSA-N".to_owned()),
            ..Default::default()
        };
        let mut resp = blank_compound_resp();
        enrich_compound_with_federated(&gw, FederatedQueryMode::KAnonymityAndBlurred, &q, &mut resp);
        assert_eq!(resp.federated_compounds.len(), 1);
        assert_eq!(resp.federated_compounds[0].identifier, "CHEMBL25");
        assert_eq!(
            resp.federated_audit
                .as_ref()
                .and_then(|a| a.k_anon_prefix_sent.as_deref()),
            Some("BSYN")
        );
        assert!(resp.chembl_summary.is_some());
    }

    #[test]
    fn federated_allowlist_merges_pubchem_chembl_and_openalex() {
        let gw = FederatedGateway::hybrid_opt_in(
            Box::new(MockTransport::new()),
            EgressLruCache::open_in_memory(32, 600).expect("cache"),
            HostRateLimiter::new(20, Duration::from_secs(1)),
            None,
        );
        let q = CompoundLookupQuery {
            name: Some("Aspirin".to_owned()),
            ..Default::default()
        };
        let mut resp = blank_compound_resp();
        enrich_compound_with_federated(&gw, FederatedQueryMode::FederatedOpenAllowlist, &q, &mut resp);
        assert_eq!(resp.query_inchikey.as_deref(), Some("BSYNRYMUTXBXSQ-UHFFFAOYSA-N"));
        assert_eq!(resp.federated_compounds.len(), 2);
        assert_eq!(resp.federated_literature.len(), 1);
        assert!(resp
            .external_links
            .iter()
            .any(|l| l.id_type == "PubChem CID" && l.identifier == "2244"));
        assert!(resp
            .external_links
            .iter()
            .any(|l| l.id_type == "ChEMBL ID" && l.identifier == "CHEMBL25"));
        assert_eq!(
            resp.effective_privacy_mode.as_deref(),
            Some("federated_open_allowlist")
        );
    }

    #[test]
    fn ssrf_ip_filter_blocks_private_loopback_cgnat_link_local_ula_mapped_and_nat64() {
        for blocked in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.255.254",
            "169.254.169.254",
            "0.0.0.0",
            "::",
            "::1",
            "fe80::1",
            "fc00::1",
            "fd12:3456::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:100.64.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::127.0.0.1",
            "64:ff9b::10.0.0.1",
            "64:ff9b::169.254.169.254",
            "64:ff9b:1::192.168.1.1",
        ] {
            let ip: IpAddr = blocked.parse().expect("valid test IP");
            assert!(is_forbidden_ip(ip), "expected IP {blocked} to be forbidden");
        }

        for allowed in [
            "1.1.1.1",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.1",
            "130.14.29.110",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
            "64:ff9b::8.8.8.8",
        ] {
            let ip: IpAddr = allowed.parse().expect("valid test IP");
            assert!(!is_forbidden_ip(ip), "expected public IP {allowed} to be allowed");
        }
    }

    #[cfg(feature = "federated-http")]
    #[test]
    fn reqwest_transport_initializes_with_safe_dns_and_versioned_ua() {
        let transport = ReqwestFederatedTransport::new().expect("transport initializes");
        assert!(ReqwestFederatedTransport::USER_AGENT.contains(env!("CARGO_PKG_VERSION")));
        assert!(format!("{transport:?}").contains("ReqwestFederatedTransport"));
    }

    #[test]
    fn pubchem_smiles_uses_post_form_chembl_uses_only_and_links_deduplicate() {
        use std::sync::Arc;

        #[derive(Debug)]
        struct SharedMock(Arc<MockTransport>);
        impl FederatedTransport for SharedMock {
            fn fetch_https_json(
                &self,
                url: &Url,
                payload_json: Option<&str>,
            ) -> Result<String, LookupError> {
                self.0.fetch_https_json(url, payload_json)
            }
            fn fetch_https_form_json(
                &self,
                url: &Url,
                form_body: &str,
            ) -> Result<String, LookupError> {
                self.0.fetch_https_form_json(url, form_body)
            }
        }

        let mock = Arc::new(MockTransport::new());
        let gw = FederatedGateway::hybrid_opt_in(
            Box::new(SharedMock(Arc::clone(&mock))),
            EgressLruCache::open_in_memory(32, 600).expect("cache"),
            HostRateLimiter::new(20, Duration::from_secs(1)),
            None,
        );

        let q = CompoundLookupQuery {
            smiles: Some(r"F/C=C\C#N".to_owned()),
            ..Default::default()
        };
        let mut resp = blank_compound_resp();
        // Pre-populate local shard links to verify zero duplicate badges after federated merge.
        resp.external_links.push(ExternalCompoundLink {
            id_type: "PubChem CID".to_owned(),
            identifier: "2244".to_owned(),
            url: "https://pubchem.ncbi.nlm.nih.gov/compound/2244".to_owned(),
        });
        resp.external_links.push(ExternalCompoundLink {
            id_type: "ChEMBL ID".to_owned(),
            identifier: "CHEMBL25".to_owned(),
            url: "https://www.ebi.ac.uk/chembl/compound_report_card/CHEMBL25/".to_owned(),
        });

        enrich_compound_with_federated(&gw, FederatedQueryMode::FederatedOpenAllowlist, &q, &mut resp);

        let forms = mock.seen_form_bodies.lock().unwrap();
        assert_eq!(forms.len(), 1, "SMILES must use POST form endpoint");
        assert!(forms[0].0.ends_with("/compound/smiles/property/MolecularFormula,MolecularWeight,CanonicalSMILES,ConnectivitySMILES,InChIKey,IUPACName,Title/JSON"));
        assert_eq!(forms[0].1, "smiles=F%2FC%3DC%5CC%23N");

        let urls = mock.seen_urls.lock().unwrap();
        let chembl_call = urls
            .iter()
            .find(|u| u.contains("www.ebi.ac.uk/chembl/api/data/molecule.json"))
            .expect("ChEMBL URL called");
        assert!(
            chembl_call.contains("&only=molecule_chembl_id,pref_name,max_phase,molecule_structures__standard_inchi_key,molecule_structures__canonical_smiles,molecule_properties__full_molformula,molecule_properties__full_mwt"),
            "ChEMBL query must include &only= field projection: {chembl_call}"
        );

        // Zero duplicate external links!
        assert_eq!(
            resp.external_links
                .iter()
                .filter(|l| l.id_type == "PubChem CID")
                .count(),
            1
        );
        assert_eq!(
            resp.external_links
                .iter()
                .filter(|l| l.id_type == "ChEMBL ID")
                .count(),
            1
        );
    }

    #[test]
    fn cas_rn_rejection_sets_live_queried_false_with_explanatory_note() {
        let gw = FederatedGateway::hybrid_opt_in(
            Box::new(MockTransport::new()),
            EgressLruCache::open_in_memory(32, 600).expect("cache"),
            HostRateLimiter::new(20, Duration::from_secs(1)),
            None,
        );
        let q = CompoundLookupQuery {
            name: Some("50-78-2".to_owned()),
            ..Default::default()
        };
        let mut resp = blank_compound_resp();
        enrich_compound_with_federated(&gw, FederatedQueryMode::FederatedOpenAllowlist, &q, &mut resp);

        let audit = resp.federated_audit.expect("audit present");
        assert!(!audit.live_queried);
        assert!(audit.sources_queried.is_empty());
        assert!(audit.notes.iter().any(|n| n.contains("CAS Registry Number")));
    }

    #[test]
    fn reactions_federated_rejects_smiles_tokens_and_derives_terms_from_3part_rxn_on_zero_local_hits() {
        use std::sync::Arc;

        #[derive(Debug)]
        struct SharedMock(Arc<MockTransport>);
        impl FederatedTransport for SharedMock {
            fn fetch_https_json(
                &self,
                url: &Url,
                payload_json: Option<&str>,
            ) -> Result<String, LookupError> {
                self.0.fetch_https_json(url, payload_json)
            }
        }

        let mock = Arc::new(MockTransport::new());
        let gw = FederatedGateway::hybrid_opt_in(
            Box::new(SharedMock(Arc::clone(&mock))),
            EgressLruCache::open_in_memory(32, 600).expect("cache"),
            HostRateLimiter::new(20, Duration::from_secs(1)),
            None,
        );

        let mut resp = ReactionLookupResponse {
            clusters: Vec::new(),
            flask_prep_clusters: Vec::new(),
            nanomole_hte_clusters: Vec::new(),
            prophetic_quarantine: Vec::new(),
            total_raw_matches: 0,
            total_after_docdb_dedup: 0,
            secondary_literature_strip: Vec::new(),
            privacy_mode_used: LookupPrivacyMode::KAnonymityAndBlurred,
            effective_privacy_mode: None,
            federated_audit: None,
        };

        // Pass a 3-part reaction SMILES in `reaction_smiles` AND a hostile SMILES string in `transformation_class`.
        let q = ReactionLookupQuery {
            transformation_class: Some("Brc1ccccc1>[Pd]>c1ccccc1".to_owned()),
            reaction_smiles: Some("Brc1ccc(F)cc1.OB(O)c1ccccc1>[Pd]>Fc1ccc(-c2ccccc2)cc1".to_owned()),
            ..Default::default()
        };

        enrich_reactions_with_federated(&gw, FederatedQueryMode::KAnonymityAndBlurred, &q, &mut resp);

        let audit = resp.federated_audit.expect("audit");
        assert!(audit.live_queried);
        assert!(!resp.secondary_literature_strip.is_empty());

        let urls = mock.seen_urls.lock().unwrap();
        assert!(!urls.is_empty());
        for u in urls.iter() {
            assert!(!u.contains("Brc1"), "raw SMILES must never be transmitted: {u}");
            assert!(!u.contains("%3E"), "'>' must never be transmitted: {u}");
            assert!(!u.contains("%5BPd%5D"), "bracket atom must never be transmitted: {u}");
        }

        // Also verify `contains_smiles_tokens` blocks bracket/ring SMILES but allows real reaction names.
        assert!(contains_smiles_tokens("A>B>C"));
        assert!(contains_smiles_tokens("[Pd] catalyst"));
        assert!(contains_smiles_tokens("c1ccccc1"));
        assert!(!contains_smiles_tokens("suzuki_miyaura"));
        assert!(!contains_smiles_tokens("sn2_alkylation"));
        assert!(!contains_smiles_tokens("sp2_sp3_cross_coupling"));
    }
}

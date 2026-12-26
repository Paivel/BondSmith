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

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::compounds::{
    ChemblBioactiveSummary, CompoundLookupQuery, CompoundLookupResponse, ExternalCompoundLink,
};
use crate::license_firewall::{DataLicense, looks_like_cas_rn};
use crate::privacy::{
    FederatedGateway, LookupPrivacyMode, k_anonymity_inchikey_prefix, validate_inchikey,
};
use crate::reactions::{OpenAlexMetaPointer, ReactionLookupQuery, ReactionLookupResponse};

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
            Self::KAnonymityAndBlurred | Self::FederatedOpenAllowlist => {
                LookupPrivacyMode::KAnonymityAndBlurred
            }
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

/// Blocking HTTPS transport for [`FederatedGateway`] when the `federated-http` feature is enabled.
///
/// Enforces:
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

    pub fn new() -> Result<Self, crate::error::LookupError> {
        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(4))
            .timeout(std::time::Duration::from_secs(8))
            .user_agent(
                "BondSmith/1.3.0 (OpenScienceInfra; https://github.com/jameshyojaelee/BondSmith)",
            )
            .build()
            .map_err(|e| crate::error::LookupError::TransportError {
                message: format!("failed initializing HTTPS client: {e}"),
            })?;
        Ok(Self { client })
    }
}

#[cfg(feature = "federated-http")]
impl crate::privacy::FederatedTransport for ReqwestFederatedTransport {
    fn fetch_https_json(
        &self,
        url: &url::Url,
        payload_json: Option<&str>,
    ) -> Result<String, crate::error::LookupError> {
        use std::io::Read as _;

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

        let resp = req
            .send()
            .map_err(|e| crate::error::LookupError::TransportError {
                message: format!("HTTPS request to {} failed: {e}", url.host_str().unwrap_or("")),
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

    let mut summary = FederatedLookupSummary {
        requested_mode: mode,
        effective_mode: effective,
        live_queried: false,
        sources_queried: Vec::new(),
        live_hit_count: 0,
        k_anon_prefix_sent: None,
        notes: Vec::new(),
    };

    if effective == FederatedQueryMode::StrictOffline {
        resp.federated_audit = Some(summary);
        return;
    }

    let mut existing_links: BTreeSet<(String, String)> = resp
        .external_links
        .iter()
        .map(|l| (l.id_type.clone(), l.identifier.clone()))
        .collect();
    let mut seen_dois: BTreeSet<String> = resp
        .federated_literature
        .iter()
        .map(|p| p.doi.to_ascii_lowercase())
        .collect();

    match effective {
        FederatedQueryMode::StrictOffline => {}
        FederatedQueryMode::KAnonymityAndBlurred => {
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

            summary.live_queried = true;
            summary.k_anon_prefix_sent = Some(k_anon.prefix_4.clone());
            summary
                .sources_queried
                .push("EMBL-EBI ChEMBL (k-Anon [0..4])".to_owned());

            let url = format!(
                "https://www.ebi.ac.uk/chembl/api/data/molecule.json?molecule_structures__standard_inchi_key__istartswith={}&limit=50",
                encode_url_component(&k_anon.prefix_4)
            );
            match gateway.execute_federated_json(&url, None) {
                Ok(body) => {
                    let hits = parse_chembl_molecules(&body, "ChEMBL Live (k-Anon [0..4])");
                    let matched: Vec<FederatedCompoundHit> = hits
                        .into_iter()
                        .filter(|h| {
                            h.inchikey.as_deref().is_some_and(|cand| {
                                k_anon.matches_local_candidate(
                                    cand,
                                    query.include_connectivity_layer_matches,
                                )
                            })
                        })
                        .collect();
                    if matched.is_empty() {
                        summary.notes.push(format!(
                            "Checked EMBL-EBI ChEMBL k-Anon bucket [{}] locally: 0 exact/connectivity matches.",
                            k_anon.prefix_4
                        ));
                    } else {
                        for hit in matched {
                            merge_chembl_hit(hit, resp, &mut existing_links, &mut summary);
                        }
                    }
                }
                Err(err) => {
                    summary
                        .notes
                        .push(format!("EMBL-EBI ChEMBL k-Anon lookup unavailable: {err}"));
                }
            }
        }
        FederatedQueryMode::FederatedOpenAllowlist => {
            summary.live_queried = true;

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
                    query
                        .name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !looks_like_cas_rn(s))
                        .map(|s| ("name", s.to_owned()))
                });

            let mut resolved_title_for_lit: Option<String> = query
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !looks_like_cas_rn(s))
                .map(str::to_owned);

            if let Some((kind, value)) = pubchem_target {
                summary.sources_queried.push("PubChem (120M+)".to_owned());
                let pubchem_url = format!(
                    "https://pubchem.ncbi.nlm.nih.gov/rest/pug/compound/{kind}/{}/property/MolecularFormula,MolecularWeight,ConnectivitySMILES,InChIKey,IUPACName,Title/JSON",
                    encode_url_component(&value)
                );
                match gateway.execute_federated_json(&pubchem_url, None) {
                    Ok(body) => {
                        for hit in parse_pubchem_properties(&body) {
                            if resolved_title_for_lit.is_none() && !hit.title.is_empty() {
                                resolved_title_for_lit = Some(hit.title.clone());
                            }
                            if resp.query_inchikey.is_none()
                                && let Some(ref ik) = hit.inchikey
                                && let Ok(norm) = validate_inchikey(ik)
                            {
                                resp.connectivity_layer = Some(norm[0..14].to_owned());
                                resp.query_inchikey = Some(norm);
                            }
                            if existing_links
                                .insert(("PubChem".to_owned(), hit.identifier.clone()))
                            {
                                resp.external_links.push(ExternalCompoundLink {
                                    id_type: "PubChem".to_owned(),
                                    identifier: hit.identifier.clone(),
                                    url: hit.url.clone(),
                                });
                            }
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

            // 2) EMBL-EBI ChEMBL (~2.5M bioactive compounds)
            let chembl_url = resp
                .query_inchikey
                .as_deref()
                .and_then(|s| validate_inchikey(s).ok())
                .map(|ik| {
                    format!(
                        "https://www.ebi.ac.uk/chembl/api/data/molecule.json?molecule_structures__standard_inchi_key={}&limit=2",
                        encode_url_component(&ik)
                    )
                })
                .or_else(|| {
                    resolved_title_for_lit.as_deref().map(|nm| {
                        format!(
                            "https://www.ebi.ac.uk/chembl/api/data/molecule.json?pref_name__iexact={}&limit=2",
                            encode_url_component(nm)
                        )
                    })
                });

            if let Some(url) = chembl_url {
                summary.sources_queried.push("EMBL-EBI ChEMBL (2.5M)".to_owned());
                match gateway.execute_federated_json(&url, None) {
                    Ok(body) => {
                        let expected_ik = resp.query_inchikey.clone();
                        for hit in parse_chembl_molecules(&body, "ChEMBL Live") {
                            if let (Some(exp), Some(cand)) =
                                (expected_ik.as_deref(), hit.inchikey.as_deref())
                                && exp != cand
                                && (!query.include_connectivity_layer_matches
                                    || exp[0..14] != cand[0..14])
                            {
                                continue;
                            }
                            if resolved_title_for_lit.is_none() && !hit.title.is_empty() {
                                resolved_title_for_lit = Some(hit.title.clone());
                            }
                            merge_chembl_hit(hit, resp, &mut existing_links, &mut summary);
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
                match gateway.execute_federated_json(&oa_url, None) {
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

    resp.external_links.sort();
    resp.external_links.dedup();
    resp.federated_audit = Some(summary);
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

    let mut summary = FederatedLookupSummary {
        requested_mode: mode,
        effective_mode: effective,
        live_queried: false,
        sources_queried: Vec::new(),
        live_hit_count: 0,
        k_anon_prefix_sent: None,
        notes: Vec::new(),
    };

    if effective == FederatedQueryMode::StrictOffline {
        resp.federated_audit = Some(summary);
        return;
    }

    // Build a safe transformation search term (NEVER transmit raw reaction SMILES in any mode).
    let raw_term = query
        .transformation_class
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains(">>"))
        .map(|s| s.replace('_', " "))
        .or_else(|| {
            resp.clusters
                .first()
                .map(|c| c.transformation_class.replace('_', " "))
        })
        .or_else(|| {
            if !query.reactant_fg_tags.is_empty() || !query.product_fg_tags.is_empty() {
                let mut tags: Vec<&str> = query
                    .reactant_fg_tags
                    .iter()
                    .chain(query.product_fg_tags.iter())
                    .map(String::as_str)
                    .take(4)
                    .collect();
                tags.sort_unstable();
                tags.dedup();
                Some(tags.join(" ").replace('_', " "))
            } else {
                None
            }
        });

    let Some(term) = raw_term.filter(|s| !s.trim().is_empty()) else {
        summary.notes.push(
            "Provide a transformation name or match a local class for live OpenAlex/ChemRxiv literature search."
                .to_owned(),
        );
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

    summary.live_queried = true;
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
    match gateway.execute_federated_json(&oa_url, None) {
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
    match gateway.execute_federated_json(&cx_url, None) {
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

    resp.federated_audit = Some(summary);
}

fn merge_chembl_hit(
    hit: FederatedCompoundHit,
    resp: &mut CompoundLookupResponse,
    existing_links: &mut BTreeSet<(String, String)>,
    summary: &mut FederatedLookupSummary,
) {
    if resp.query_inchikey.is_none()
        && let Some(ref ik) = hit.inchikey
        && let Ok(norm) = validate_inchikey(ik)
    {
        resp.connectivity_layer = Some(norm[0..14].to_owned());
        resp.query_inchikey = Some(norm);
    }

    if existing_links.insert(("ChEMBL".to_owned(), hit.identifier.clone())) {
        resp.external_links.push(ExternalCompoundLink {
            id_type: "ChEMBL".to_owned(),
            identifier: hit.identifier.clone(),
            url: hit.url.clone(),
        });
    }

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
    }

    impl MockTransport {
        fn new() -> Self {
            Self {
                seen_urls: Mutex::new(Vec::new()),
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
                .expect("seen_urls lock")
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
        assert!(resp.external_links.iter().any(|l| l.identifier == "CID 2244"));
        assert!(resp.external_links.iter().any(|l| l.identifier == "CHEMBL25"));
    }
}

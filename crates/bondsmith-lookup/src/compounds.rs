use std::collections::BTreeSet;

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::byoc::ByocCatalogEntry;
use crate::error::LookupError;
use crate::federated::{FederatedCompoundHit, FederatedLookupSummary};
use crate::license_firewall::DataLicense;
use crate::privacy::{LookupPrivacyMode, validate_inchikey};
use crate::reactions::OpenAlexMetaPointer;
use crate::shards::IsolatedShardManager;

/// Query for [`lookup_compound_novelty`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompoundLookupQuery {
    pub inchikey: Option<String>,
    pub smiles: Option<String>,
    pub name: Option<String>,
    /// Match on 14-char InChIKey connectivity layer (`InChIKey[0..14]`) for tautomer/salt/stereo-agnostic prior art.
    #[serde(default = "default_true")]
    pub include_connectivity_layer_matches: bool,
    /// Query attached local BYOC `.sdf`/`.smi` catalog handle if present (never mixed with ShareAlike!).
    #[serde(default = "default_true")]
    pub include_byoc: bool,
    /// Query physically isolated `chembl_cc_by_sa_3.sqlite` shard (default `true`).
    #[serde(default = "default_true")]
    pub include_chembl_share_alike: bool,
}

impl Default for CompoundLookupQuery {
    fn default() -> Self {
        Self {
            inchikey: None,
            smiles: None,
            name: None,
            include_connectivity_layer_matches: true,
            include_byoc: true,
            include_chembl_share_alike: true,
        }
    }
}

fn default_true() -> bool {
    true
}

/// Novelty determination across local patent and open chemistry shards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoveltyStatus {
    ExactPriorArtFound,
    ConnectivityLayerMatchOnly,
    NoLocalPriorArtFound,
}

/// Patent prior-art hit from `surechembl_cc_by_4.sqlite` (`CC BY 4.0`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatentCompoundHit {
    pub record_id: String,
    pub inchikey: String,
    pub connectivity_layer: String,
    pub match_type: String,
    pub preferred_name: String,
    pub surechembl_id: String,
    pub pubchem_cid: Option<u64>,
    pub docdb_family_id: String,
    pub patent_id: String,
    pub priority_year: i32,
    pub patent_family_count: usize,
    pub license: DataLicense,
    pub attribution_tasl: String,
}

/// Bioactivity & clinical phase summary from physically isolated `chembl_cc_by_sa_3.sqlite` (`CC BY-SA 3.0`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChemblBioactiveSummary {
    pub chembl_id: String,
    pub inchikey: String,
    pub preferred_name: String,
    pub max_phase: f64,
    pub target_count: usize,
    pub bioactivity_count: usize,
    pub top_target_summary: String,
    pub pubchem_cid: Option<u64>,
    pub license: DataLicense,
    pub license_badge: String,
    pub attribution_tasl: String,
}

/// External compound identifier link (strictly open IDs: PubChem CID, ChEMBL ID, SureChEMBL, DOI — NEVER CAS RN).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ExternalCompoundLink {
    pub id_type: String,
    pub identifier: String,
    pub url: String,
}

/// Unified novelty & bioactivity response from [`lookup_compound_novelty`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompoundLookupResponse {
    pub query_inchikey: Option<String>,
    pub connectivity_layer: Option<String>,
    pub exact_match: bool,
    pub novelty_status: NoveltyStatus,
    pub patent_family_count: usize,
    pub earliest_priority_year: Option<i32>,
    pub surechembl_hits: Vec<PatentCompoundHit>,
    pub uspto_reaction_count: usize,
    pub chembl_summary: Option<ChemblBioactiveSummary>,
    pub byoc_hits: Vec<ByocCatalogEntry>,
    pub external_links: Vec<ExternalCompoundLink>,
    pub privacy_mode_used: LookupPrivacyMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_privacy_mode: Option<String>,
    #[serde(default)]
    pub federated_compounds: Vec<FederatedCompoundHit>,
    #[serde(default)]
    pub federated_literature: Vec<OpenAlexMetaPointer>,
    #[serde(default)]
    pub federated_audit: Option<FederatedLookupSummary>,
}

/// Lookup compound novelty, patent family priority, USPTO reaction occurrences, ChEMBL bioactivity
/// (`CC BY-SA 3.0` isolated shard), and optional local BYOC catalog entries.
pub fn lookup_compound_novelty(
    shards: &IsolatedShardManager,
    query: &CompoundLookupQuery,
) -> Result<CompoundLookupResponse, LookupError> {
    let validated_ik = match query.inchikey.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(validate_inchikey(raw)?),
        _ => None,
    };

    // If no InChIKey was passed, attempt resolution via name or SMILES in SureChEMBL/ChEMBL.
    let resolved_ik = if validated_ik.is_some() {
        validated_ik
    } else {
        resolve_inchikey_from_name_or_smiles(
            shards,
            query.name.as_deref(),
            query.smiles.as_deref(),
            query.include_chembl_share_alike,
        )?
    };

    let conn_layer = resolved_ik
        .as_deref()
        .and_then(|ik| ik.get(0..14))
        .map(str::to_string);

    // 1. SureChEMBL CC BY 4.0 patent novelty lookup
    let mut surechembl_hits = Vec::new();
    if let Some(ref ik) = resolved_ik {
        let mut stmt = shards.surechembl_cc_by_4.prepare(
            "SELECT record_id, inchikey, connectivity_layer, preferred_name, surechembl_id,
                    pubchem_cid, docdb_family_id, patent_id, priority_year, patent_family_count,
                    license, attribution_tasl
             FROM patent_compounds
             WHERE inchikey = ?1 OR (?2 = 1 AND connectivity_layer = ?3)
             ORDER BY (CASE WHEN inchikey = ?1 THEN 0 ELSE 1 END), priority_year ASC",
        )?;
        let include_conn = if query.include_connectivity_layer_matches {
            1
        } else {
            0
        };
        let conn_key = conn_layer.as_deref().unwrap_or("");
        let rows = stmt.query_map(params![ik, include_conn, conn_key], |row| {
            let hit_ik: String = row.get(1)?;
            let lic_raw: String = row.get(10)?;
            let cid: Option<i64> = row.get(5)?;
            Ok(PatentCompoundHit {
                record_id: row.get(0)?,
                match_type: if hit_ik == *ik {
                    "exact_inchikey".to_string()
                } else {
                    "connectivity_layer".to_string()
                },
                inchikey: hit_ik,
                connectivity_layer: row.get(2)?,
                preferred_name: row.get(3)?,
                surechembl_id: row.get(4)?,
                pubchem_cid: cid.map(|v| v as u64),
                docdb_family_id: row.get(6)?,
                patent_id: row.get(7)?,
                priority_year: row.get(8)?,
                patent_family_count: row.get::<_, i64>(9)? as usize,
                license: DataLicense::parse_tag(&lic_raw),
                attribution_tasl: row.get(11)?,
            })
        })?;
        for r in rows {
            surechembl_hits.push(r?);
        }
    }

    // 2. USPTO CC0 reaction occurrences (distinct DOCDB families citing this compound).
    // Use indexed prefix range on `product_inchikey` (`idx_rxn_product_ik`) before scanning `reactant_inchikeys`.
    let uspto_reaction_count = if let Some(ref conn) = conn_layer {
        let upper_bound = ascii_prefix_upper_bound(conn);
        let cnt: i64 = shards.uspto_cc0.query_row(
            "SELECT COUNT(*) FROM (
                SELECT docdb_family_id FROM reactions
                WHERE product_inchikey >= ?1 AND product_inchikey < ?2
                UNION
                SELECT docdb_family_id FROM reactions
                WHERE reactant_inchikeys != '' AND INSTR(reactant_inchikeys, ?1) > 0
            )",
            params![conn, upper_bound],
            |r| r.get(0),
        )?;
        cnt as usize
    } else {
        0
    };

    // 3. Physically isolated ChEMBL CC BY-SA 3.0 bioactive summary
    let chembl_summary = if query.include_chembl_share_alike
        && let Some(ref ik) = resolved_ik
    {
        let include_conn = if query.include_connectivity_layer_matches {
            1
        } else {
            0
        };
        let mut stmt = shards.chembl_cc_by_sa_3.prepare(
            "SELECT chembl_id, inchikey, preferred_name, max_phase, target_count,
                    bioactivity_count, top_target_summary, pubchem_cid, license, attribution_tasl
             FROM chembl_compounds
             WHERE inchikey = ?1 OR (?2 = 1 AND connectivity_layer = ?3)
             ORDER BY (CASE WHEN inchikey = ?1 THEN 0 ELSE 1 END), max_phase DESC, target_count DESC
             LIMIT 1",
        )?;
        let conn_key = conn_layer.as_deref().unwrap_or("");
        let mut rows = stmt.query_map(params![ik, include_conn, conn_key], |row| {
            let cid: Option<i64> = row.get(7)?;
            let lic_raw: String = row.get(8)?;
            Ok(ChemblBioactiveSummary {
                chembl_id: row.get(0)?,
                inchikey: row.get(1)?,
                preferred_name: row.get(2)?,
                max_phase: row.get(3)?,
                target_count: row.get::<_, i64>(4)? as usize,
                bioactivity_count: row.get::<_, i64>(5)? as usize,
                top_target_summary: row.get(6)?,
                pubchem_cid: cid.map(|v| v as u64),
                license: DataLicense::parse_tag(&lic_raw),
                license_badge: "CC BY-SA 3.0 (Isolated)".to_string(),
                attribution_tasl: row.get(9)?,
            })
        })?;
        rows.next().transpose()?
    } else {
        None
    };

    // 4. Optional local BYOC catalog handle (strictly isolated from ShareAlike!)
    let byoc_hits = if query.include_byoc
        && let Some(byoc) = shards.byoc()
    {
        byoc.lookup(
            resolved_ik.as_deref(),
            if query.include_connectivity_layer_matches {
                conn_layer.as_deref()
            } else {
                None
            },
            query.smiles.as_deref(),
        )?
    } else {
        Vec::new()
    };

    // Aggregate novelty metrics & external open links (ZERO CAS RN!).
    let exact_match = surechembl_hits
        .iter()
        .any(|h| h.match_type == "exact_inchikey")
        || chembl_summary
            .as_ref()
            .zip(resolved_ik.as_ref())
            .is_some_and(|(c, ik)| c.inchikey == *ik);

    let novelty_status = if exact_match {
        NoveltyStatus::ExactPriorArtFound
    } else if !surechembl_hits.is_empty() || chembl_summary.is_some() || uspto_reaction_count > 0 {
        NoveltyStatus::ConnectivityLayerMatchOnly
    } else {
        NoveltyStatus::NoLocalPriorArtFound
    };

    let patent_family_count: usize = surechembl_hits.iter().map(|h| h.patent_family_count).sum();
    let earliest_priority_year = surechembl_hits.iter().map(|h| h.priority_year).min();

    let mut link_set = BTreeSet::new();
    for hit in &surechembl_hits {
        link_set.insert(ExternalCompoundLink {
            id_type: "SureChEMBL".to_string(),
            identifier: hit.surechembl_id.clone(),
            url: format!("https://www.surechembl.org/chemical/{}", hit.surechembl_id),
        });
        if let Some(cid) = hit.pubchem_cid {
            link_set.insert(ExternalCompoundLink {
                id_type: "PubChem CID".to_string(),
                identifier: cid.to_string(),
                url: format!("https://pubchem.ncbi.nlm.nih.gov/compound/{cid}"),
            });
        }
    }
    if let Some(ref c) = chembl_summary {
        link_set.insert(ExternalCompoundLink {
            id_type: "ChEMBL ID".to_string(),
            identifier: c.chembl_id.clone(),
            url: format!("https://www.ebi.ac.uk/chembl/compound_report_card/{}/", c.chembl_id),
        });
        if let Some(cid) = c.pubchem_cid {
            link_set.insert(ExternalCompoundLink {
                id_type: "PubChem CID".to_string(),
                identifier: cid.to_string(),
                url: format!("https://pubchem.ncbi.nlm.nih.gov/compound/{cid}"),
            });
        }
    }

    let mut seen_urls = BTreeSet::new();
    let external_links: Vec<ExternalCompoundLink> = link_set
        .into_iter()
        .filter(|l| {
            let norm = l.url.trim().trim_end_matches('/').to_ascii_lowercase();
            seen_urls.insert(norm)
        })
        .collect();

    Ok(CompoundLookupResponse {
        query_inchikey: resolved_ik,
        connectivity_layer: conn_layer,
        exact_match,
        novelty_status,
        patent_family_count,
        earliest_priority_year,
        surechembl_hits,
        uspto_reaction_count,
        chembl_summary,
        byoc_hits,
        external_links,
        privacy_mode_used: shards.privacy_mode(),
        effective_privacy_mode: None,
        federated_compounds: Vec::new(),
        federated_literature: Vec::new(),
        federated_audit: None,
    })
}

fn escape_sql_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out
}

/// Computes the exclusive upper bound for a SQLite binary-collation prefix range (`col >= prefix AND col < upper`).
fn ascii_prefix_upper_bound(prefix: &str) -> String {
    let mut bytes = prefix.as_bytes().to_vec();
    if let Some(last) = bytes.last_mut()
        && *last < 0x7F
    {
        *last += 1;
        if let Ok(s) = String::from_utf8(bytes) {
            return s;
        }
    }
    format!("{prefix}\u{10FFFF}")
}

fn resolve_inchikey_from_name_or_smiles(
    shards: &IsolatedShardManager,
    name: Option<&str>,
    smiles: Option<&str>,
    include_chembl_share_alike: bool,
) -> Result<Option<String>, LookupError> {
    if let Some(smi) = smiles.map(str::trim).filter(|s| !s.is_empty()) {
        let mut stmt = shards
            .surechembl_cc_by_4
            .prepare("SELECT inchikey FROM patent_compounds WHERE smiles = ?1 LIMIT 10")?;
        for r in stmt.query_map(params![smi], |r| r.get::<_, String>(0))? {
            if let Ok(norm) = validate_inchikey(&r?) {
                return Ok(Some(norm));
            }
        }

        if include_chembl_share_alike {
            let mut stmt_chembl = shards
                .chembl_cc_by_sa_3
                .prepare("SELECT inchikey FROM chembl_compounds WHERE smiles = ?1 LIMIT 10")?;
            for r in stmt_chembl.query_map(params![smi], |r| r.get::<_, String>(0))? {
                if let Ok(norm) = validate_inchikey(&r?) {
                    return Ok(Some(norm));
                }
            }
        }
    }

    if let Some(nm) = name.map(str::trim).filter(|s| !s.is_empty()) {
        let exact = nm.to_ascii_lowercase();

        // 1) Try exact case-insensitive matches before substring LIKE.
        let mut stmt_exact = shards.surechembl_cc_by_4.prepare(
            "SELECT inchikey FROM patent_compounds WHERE LOWER(preferred_name) = ?1 LIMIT 10",
        )?;
        for r in stmt_exact.query_map(params![exact], |r| r.get::<_, String>(0))? {
            if let Ok(norm) = validate_inchikey(&r?) {
                return Ok(Some(norm));
            }
        }

        if include_chembl_share_alike {
            let mut stmt_chembl_exact = shards.chembl_cc_by_sa_3.prepare(
                "SELECT inchikey FROM chembl_compounds WHERE LOWER(preferred_name) = ?1 LIMIT 10",
            )?;
            for r in stmt_chembl_exact.query_map(params![exact], |r| r.get::<_, String>(0))? {
                if let Ok(norm) = validate_inchikey(&r?) {
                    return Ok(Some(norm));
                }
            }
        }

        let mut stmt_nmr_exact = shards.open_nmr_cc0_ccby.prepare(
            "SELECT inchikey FROM reference_nmr_spectra WHERE LOWER(compound_name) = ?1 LIMIT 10",
        )?;
        for r in stmt_nmr_exact.query_map(params![exact], |r| r.get::<_, String>(0))? {
            if let Ok(norm) = validate_inchikey(&r?) {
                return Ok(Some(norm));
            }
        }

        // 2) Escaped substring LIKE fallback (`\`, `%`, `_` escaped).
        let pat = format!("%{}%", escape_sql_like(&exact));
        let mut stmt = shards.surechembl_cc_by_4.prepare(
            "SELECT inchikey FROM patent_compounds WHERE LOWER(preferred_name) LIKE ?1 ESCAPE '\\' LIMIT 10",
        )?;
        for r in stmt.query_map(params![pat], |r| r.get::<_, String>(0))? {
            if let Ok(norm) = validate_inchikey(&r?) {
                return Ok(Some(norm));
            }
        }

        if include_chembl_share_alike {
            let mut stmt_chembl = shards.chembl_cc_by_sa_3.prepare(
                "SELECT inchikey FROM chembl_compounds WHERE LOWER(preferred_name) LIKE ?1 ESCAPE '\\' LIMIT 10",
            )?;
            for r in stmt_chembl.query_map(params![pat], |r| r.get::<_, String>(0))? {
                if let Ok(norm) = validate_inchikey(&r?) {
                    return Ok(Some(norm));
                }
            }
        }

        let mut stmt_nmr = shards.open_nmr_cc0_ccby.prepare(
            "SELECT inchikey FROM reference_nmr_spectra WHERE LOWER(compound_name) LIKE ?1 ESCAPE '\\' LIMIT 10",
        )?;
        for r in stmt_nmr.query_map(params![pat], |r| r.get::<_, String>(0))? {
            if let Ok(norm) = validate_inchikey(&r?) {
                return Ok(Some(norm));
            }
        }
    }

    Ok(None)
}

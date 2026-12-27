use std::collections::{BTreeMap, BTreeSet};

use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, params_from_iter};
use serde::{Deserialize, Serialize};

use crate::error::LookupError;
use crate::federated::FederatedLookupSummary;
use crate::license_firewall::DataLicense;
use crate::privacy::{LookupPrivacyMode, blur_reaction_center, split_reaction_smiles};
use crate::shards::{IsolatedShardManager, SHARD_ORD_CC_BY_SA_4, SHARD_USPTO_CC0};

/// Experimental scale classification separating bench flask preps from nanomole HTE screens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScaleClass {
    FlaskPrep,
    ProcessScale,
    NanomoleHte,
    Unknown,
}

impl ScaleClass {
    pub fn parse_tag(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "flask_prep" | "flask" | "bench" => Self::FlaskPrep,
            "nanomole_hte" | "hte" | "microscale_hte" => Self::NanomoleHte,
            "process_scale" | "process" | "pilot" => Self::ProcessScale,
            _ => Self::Unknown,
        }
    }
}

/// ACS GCI Pharmaceutical Roundtable solvent sustainability rating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GreenSolventRating {
    Recommended,
    Problematic,
    Hazardous,
    HighlyHazardous,
    Unknown,
}

/// Classify a solvent or solvent mixture according to the ACS GCI solvent guide
/// (for mixtures like `1,4-Dioxane/H2O`, the worst component determines the overall rating).
pub fn classify_green_solvent(solvent: &str) -> GreenSolventRating {
    let norm = solvent.trim().to_ascii_lowercase();
    if norm.is_empty() {
        return GreenSolventRating::Unknown;
    }

    // Check most severe classes first so mixtures inherit their worst component rating.
    let highly_hazardous = [
        "benzene",
        "ccl4",
        "chcl3",
        "chloroform",
        "dce",
        "1,2-dichloroethane",
        "hmpa",
        "diethyl ether",
        "et2o",
        "pentane",
        "hexane",
        "nitromethane",
    ];
    if highly_hazardous.iter().any(|s| norm.contains(s)) {
        return GreenSolventRating::HighlyHazardous;
    }

    let hazardous = [
        "dmf",
        "dmac",
        "nmp",
        "dcm",
        "ch2cl2",
        "dichloromethane",
        "dioxane",
        "dme",
        "dimethoxyethane",
        "pyridine",
    ];
    if hazardous.iter().any(|s| norm.contains(s)) {
        return GreenSolventRating::Hazardous;
    }

    let problematic = ["toluene", "thf", "mecn", "acetonitrile", "meoh", "dmso", "acoh", "tfa"];
    // Guard against matching "2-methf" as plain "thf"
    let stripped_methf = norm.replace("2-methf", "");
    if problematic.iter().any(|s| stripped_methf.contains(s)) {
        return GreenSolventRating::Problematic;
    }

    let recommended = [
        "h2o",
        "water",
        "etoh",
        "ethanol",
        "iproh",
        "isopropanol",
        "tbuoh",
        "etoac",
        "ethyl acetate",
        "iproac",
        "2-methf",
        "anisole",
        "acetone",
        "dmc",
        "cyrene",
    ];
    if recommended.iter().any(|s| norm.contains(s)) {
        return GreenSolventRating::Recommended;
    }

    GreenSolventRating::Unknown
}

/// Query parameters for [`lookup_reaction_precedents`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReactionLookupQuery {
    pub transformation_class: Option<String>,
    pub reaction_smiles: Option<String>,
    pub blurred_center_smiles: Option<String>,
    #[serde(default)]
    pub reactant_fg_tags: Vec<String>,
    #[serde(default)]
    pub product_fg_tags: Vec<String>,
    #[serde(default)]
    pub exclude_prophetic: bool,
    pub scale_filter: Option<ScaleClass>,
    #[serde(default)]
    pub green_solvent_only: bool,
    pub max_temp_c: Option<f64>,
    pub metal_filter: Option<String>,
    /// Whether to also query the physically isolated `ord_cc_by_sa_4.sqlite` shard (default `true`).
    #[serde(default = "default_true")]
    pub include_share_alike_shards: bool,
    pub limit_clusters: Option<usize>,
}

impl Default for ReactionLookupQuery {
    fn default() -> Self {
        Self {
            transformation_class: None,
            reaction_smiles: None,
            blurred_center_smiles: None,
            reactant_fg_tags: Vec::new(),
            product_fg_tags: Vec::new(),
            exclude_prophetic: false,
            scale_filter: None,
            green_solvent_only: false,
            max_temp_c: None,
            metal_filter: None,
            include_share_alike_shards: true,
            limit_clusters: None,
        }
    }
}

fn default_true() -> bool {
    true
}

/// Individual reagent/catalyst/ligand/base item inside a [`StoichiometryTransferPayload`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReagentTransferItem {
    pub name: String,
    pub role: String,
    pub equiv: Option<f64>,
    pub smiles: Option<String>,
}

/// Ready-to-use stoichiometry transfer payload for 1-click `[Send to BondSmith Stoichiometry]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoichiometryTransferPayload {
    pub cluster_id: String,
    pub transformation_class: String,
    pub catalyst: Option<ReagentTransferItem>,
    pub ligand: Option<ReagentTransferItem>,
    pub base: Option<ReagentTransferItem>,
    pub reagents: Vec<ReagentTransferItem>,
    pub solvent: String,
    pub green_solvent_rating: GreenSolventRating,
    pub temp_c: Option<f64>,
    pub time_hours: Option<f64>,
    pub atmosphere: String,
    pub citation_id: String,
    pub citation_doi_or_patent: String,
    pub license: DataLicense,
    pub attribution_tasl: String,
}

/// Deduplicated canonical reaction exemplar inside a cluster card.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReactionExemplar {
    pub record_id: String,
    pub source_shard: String,
    pub source: String,
    pub license: DataLicense,
    pub attribution_tasl: String,
    pub reaction_smiles: String,
    pub yield_pct: Option<f64>,
    pub scale_class: ScaleClass,
    pub scale_mmol: Option<f64>,
    pub prophetic: bool,
    pub docdb_family_id: String,
    pub canonical_publication_id: String,
    pub collapsed_family_count: usize,
    pub collapsed_publications: Vec<String>,
    pub doi_or_patent: String,
    pub year: i32,
    pub solvent: String,
    pub temp_c: Option<f64>,
    pub time_hours: Option<f64>,
    pub metal: String,
}

/// Grouped condition cluster card summarizing precedents with DOCDB family deduplication,
/// ACS solvent rating, license badges, and a 1-click `[Send to Stoichiometry]` payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransformationClusterCard {
    pub cluster_id: String,
    pub transformation_class: String,
    pub condition_label: String,
    pub scale_class: ScaleClass,
    pub prophetic_only: bool,
    pub representative_yield_median_pct: Option<f64>,
    pub yield_min_pct: Option<f64>,
    pub yield_max_pct: Option<f64>,
    pub experimental_count: usize,
    pub prophetic_count: usize,
    pub collapsed_family_count: usize,
    pub raw_record_count: usize,
    pub green_solvent_rating: GreenSolventRating,
    pub workup_tags: Vec<String>,
    pub source_shards: Vec<String>,
    pub license_badges: Vec<String>,
    pub attribution_tasl: Vec<String>,
    pub stoichiometry_payload: StoichiometryTransferPayload,
    pub exemplars: Vec<ReactionExemplar>,
}

/// Strictly `CC0` bibliographic metadata pointer for the secondary literature strip.
/// Never contains paywalled procedure text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAlexMetaPointer {
    pub doi: String,
    pub title: String,
    pub journal: String,
    pub year: i32,
    pub transformation_class: String,
    pub source_kind: String,
    pub badge: String,
    pub external_url: String,
    pub license: DataLicense,
}

/// Structured response from [`lookup_reaction_precedents`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReactionLookupResponse {
    pub clusters: Vec<TransformationClusterCard>,
    pub flask_prep_clusters: Vec<TransformationClusterCard>,
    pub nanomole_hte_clusters: Vec<TransformationClusterCard>,
    pub prophetic_quarantine: Vec<ReactionExemplar>,
    pub total_raw_matches: usize,
    pub total_after_docdb_dedup: usize,
    pub secondary_literature_strip: Vec<OpenAlexMetaPointer>,
    pub privacy_mode_used: LookupPrivacyMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_privacy_mode: Option<String>,
    #[serde(default)]
    pub federated_audit: Option<FederatedLookupSummary>,
}

#[derive(Debug, Clone)]
struct RawReactionRow {
    source_shard: String,
    record_id: String,
    source: String,
    license: DataLicense,
    attribution_tasl: String,
    transformation_class: String,
    condition_cluster: String,
    reaction_smiles: String,
    reactant_fg_tags: Vec<String>,
    product_fg_tags: Vec<String>,
    catalyst: String,
    catalyst_equiv: Option<f64>,
    ligand: String,
    ligand_equiv: Option<f64>,
    base: String,
    base_equiv: Option<f64>,
    reagents_json: String,
    solvent: String,
    temp_c: Option<f64>,
    time_hours: Option<f64>,
    atmosphere: String,
    yield_pct: Option<f64>,
    scale_class: ScaleClass,
    scale_mmol: Option<f64>,
    prophetic: bool,
    docdb_family_id: String,
    publication_id: String,
    doi_or_patent: String,
    year: i32,
    metal: String,
    workup_tags: Vec<String>,
}

/// Lookup open reaction precedents across physically isolated `USPTO (CC0)` and `ORD (CC BY-SA 4.0)`
/// SQLite shards, applying DOCDB patent-family deduplication, Flask vs. Nanomole HTE separation,
/// Prophetic Claim quarantine, ACS green-solvent rating, and `CC0` secondary literature pointers.
pub fn lookup_reaction_precedents(
    shards: &IsolatedShardManager,
    query: &ReactionLookupQuery,
) -> Result<ReactionLookupResponse, LookupError> {
    // Derive optional reactive functional-group tags from reaction_smiles / blurred_center_smiles
    // (supporting both 2-part `A>>C` and 3-part `A>B>C` reaction SMILES).
    let raw_rxn_inputs: Vec<&str> = [&query.reaction_smiles, &query.blurred_center_smiles]
        .into_iter()
        .flatten()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let has_rxn_smiles_input = !raw_rxn_inputs.is_empty();

    let mut derived_fg_tags: BTreeSet<String> = BTreeSet::new();
    for raw_rxn in &raw_rxn_inputs {
        if let Some((lhs, rhs)) = split_reaction_smiles(raw_rxn)
            && let Ok(preview) = blur_reaction_center(lhs, rhs, 2)
        {
            for t in preview.reactive_center_tags {
                derived_fg_tags.insert(t);
            }
        }
    }

    // Normalize query criteria once for both SQL pushdown and post-filter checks.
    let norm_class = query
        .transformation_class
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase().replace([' ', '-'], "_"))
        .filter(|s| !s.is_empty());
    let norm_metal = query
        .metal_filter
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let req_r_tags: Vec<String> = query
        .reactant_fg_tags
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let req_p_tags: Vec<String> = query
        .product_fg_tags
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let require_rxn_smiles_substring = norm_class.is_none()
        && req_r_tags.is_empty()
        && req_p_tags.is_empty()
        && has_rxn_smiles_input
        && derived_fg_tags.is_empty();

    let sql_filter = ReactionSqlFilter {
        norm_class: norm_class.as_deref(),
        exclude_prophetic: query.exclude_prophetic,
        scale_filter: query.scale_filter,
        max_temp_c: query.max_temp_c,
        norm_metal: norm_metal.as_deref(),
        req_r_tags: &req_r_tags,
        req_p_tags: &req_p_tags,
        rxn_smiles_substrings: if require_rxn_smiles_substring {
            &raw_rxn_inputs
        } else {
            &[]
        },
        row_limit: match query.limit_clusters {
            Some(0) => Some(0),
            Some(k) => Some((k.saturating_mul(250)).clamp(2_000, 50_000) as i64),
            None => Some(50_000),
        },
    };

    // Query each shard through its own physically separate connection (NEVER ATTACHed!).
    let mut raw_rows = load_reactions_from_shard(&shards.uspto_cc0, SHARD_USPTO_CC0, &sql_filter)?;
    if query.include_share_alike_shards {
        raw_rows.extend(load_reactions_from_shard(
            &shards.ord_cc_by_sa_4,
            SHARD_ORD_CC_BY_SA_4,
            &sql_filter,
        )?);
    }

    let mut matched: Vec<RawReactionRow> = Vec::new();
    for row in raw_rows {
        if let Some(ref cls) = norm_class
            && !row.transformation_class.to_ascii_lowercase().contains(cls)
        {
            continue;
        }
        if query.exclude_prophetic && row.prophetic {
            continue;
        }
        if let Some(scale) = query.scale_filter
            && row.scale_class != scale
        {
            continue;
        }
        if query.green_solvent_only
            && classify_green_solvent(&row.solvent) != GreenSolventRating::Recommended
        {
            continue;
        }
        if let Some(max_t) = query.max_temp_c
            && let Some(t) = row.temp_c
            && t > max_t
        {
            continue;
        }
        if let Some(ref m) = norm_metal
            && row.metal.to_ascii_lowercase() != *m
        {
            continue;
        }
        if !req_r_tags.is_empty()
            && !req_r_tags
                .iter()
                .all(|t| row.reactant_fg_tags.iter().any(|rt| rt.contains(t)))
        {
            continue;
        }
        if !req_p_tags.is_empty()
            && !req_p_tags
                .iter()
                .all(|t| row.product_fg_tags.iter().any(|pt| pt.contains(t)))
        {
            continue;
        }
        // If only reaction_smiles / blurred_center_smiles was given (no explicit class/tags),
        // require derived reactive FG tag overlap OR exact/substring reaction SMILES match
        // (and when 0 tags were derived, require exact/substring reaction SMILES match so we
        // NEVER dump the entire database).
        if norm_class.is_none()
            && req_r_tags.is_empty()
            && req_p_tags.is_empty()
            && has_rxn_smiles_input
        {
            let rxn_match = raw_rxn_inputs
                .iter()
                .any(|q| row.reaction_smiles == *q || row.reaction_smiles.contains(q));
            if derived_fg_tags.is_empty() {
                if !rxn_match {
                    continue;
                }
            } else {
                let row_all_tags: BTreeSet<&str> = row
                    .reactant_fg_tags
                    .iter()
                    .chain(row.product_fg_tags.iter())
                    .map(String::as_str)
                    .collect();
                let overlap = derived_fg_tags
                    .iter()
                    .filter(|t| row_all_tags.contains(t.as_str()))
                    .count();
                if overlap == 0 && !rxn_match {
                    continue;
                }
            }
        }
        matched.push(row);
    }

    let total_raw_matches = matched.len();

    // DOCDB patent-family deduplication:
    // Group by (transformation_class, condition_cluster, scale_class, prophetic, docdb_family_id)
    // so 11 duplicate patent filings collapse into 1 canonical entry with collapsed_family_count = 11!
    type FamKey = (String, String, ScaleClass, bool, String);
    let mut by_family: BTreeMap<FamKey, Vec<RawReactionRow>> = BTreeMap::new();
    for row in matched {
        let key = (
            row.transformation_class.clone(),
            row.condition_cluster.clone(),
            row.scale_class,
            row.prophetic,
            row.docdb_family_id.clone(),
        );
        by_family.entry(key).or_default().push(row);
    }

    let mut deduped_entries: Vec<(RawReactionRow, ReactionExemplar)> = Vec::new();
    for (_key, mut fam_rows) in by_family {
        // Canonical ordering: prefer non-prophetic, highest yield, US/EP grant, earliest year, deterministic ID.
        fam_rows.sort_by(|a, b| {
            a.prophetic
                .cmp(&b.prophetic)
                .then_with(|| {
                    b.yield_pct
                        .unwrap_or(-1.0)
                        .total_cmp(&a.yield_pct.unwrap_or(-1.0))
                })
                .then_with(|| {
                    let a_us = a.publication_id.starts_with("US") && a.publication_id.ends_with("B2");
                    let b_us = b.publication_id.starts_with("US") && b.publication_id.ends_with("B2");
                    b_us.cmp(&a_us)
                })
                .then_with(|| a.year.cmp(&b.year))
                .then_with(|| a.record_id.cmp(&b.record_id))
        });

        let collapsed_family_count = fam_rows.len();
        let collapsed_publications: Vec<String> = fam_rows
            .iter()
            .map(|r| r.publication_id.clone())
            .collect();
        let rep = fam_rows.remove(0);

        let exemplar = ReactionExemplar {
            record_id: rep.record_id.clone(),
            source_shard: rep.source_shard.clone(),
            source: rep.source.clone(),
            license: rep.license,
            attribution_tasl: rep.attribution_tasl.clone(),
            reaction_smiles: rep.reaction_smiles.clone(),
            yield_pct: rep.yield_pct,
            scale_class: rep.scale_class,
            scale_mmol: rep.scale_mmol,
            prophetic: rep.prophetic,
            docdb_family_id: rep.docdb_family_id.clone(),
            canonical_publication_id: rep.publication_id.clone(),
            collapsed_family_count,
            collapsed_publications,
            doi_or_patent: rep.doi_or_patent.clone(),
            year: rep.year,
            solvent: rep.solvent.clone(),
            temp_c: rep.temp_c,
            time_hours: rep.time_hours,
            metal: rep.metal.clone(),
        };
        deduped_entries.push((rep, exemplar));
    }

    let total_after_docdb_dedup = deduped_entries.len();

    // Collect prophetic entries into quarantine (while keeping prophetic-only clusters ranked last if not excluded).
    let prophetic_quarantine: Vec<ReactionExemplar> = deduped_entries
        .iter()
        .filter(|(_, ex)| ex.prophetic)
        .map(|(_, ex)| ex.clone())
        .collect();

    // Group deduplicated entries into TransformationClusterCards separated by
    // (transformation_class, condition_cluster, scale_class, prophetic_only).
    type ClusterKey = (String, String, ScaleClass, bool);
    let mut grouped: BTreeMap<ClusterKey, Vec<(RawReactionRow, ReactionExemplar)>> = BTreeMap::new();
    for entry in deduped_entries {
        let key = (
            entry.0.transformation_class.clone(),
            entry.0.condition_cluster.clone(),
            entry.0.scale_class,
            entry.0.prophetic,
        );
        grouped.entry(key).or_default().push(entry);
    }

    let mut matched_classes = BTreeSet::new();
    let mut clusters: Vec<TransformationClusterCard> = Vec::with_capacity(grouped.len());

    for ((t_class, cond_label, scale_class, prophetic_only), items) in grouped {
        matched_classes.insert(t_class.clone());

        let mut yields: Vec<f64> = items
            .iter()
            .filter(|(_, ex)| !ex.prophetic)
            .filter_map(|(_, ex)| ex.yield_pct)
            .collect();
        yields.sort_by(f64::total_cmp);

        let representative_yield_median_pct = if yields.is_empty() {
            None
        } else {
            let mid = yields.len() / 2;
            if yields.len() % 2 == 1 {
                Some(yields[mid])
            } else {
                Some((yields[mid - 1] + yields[mid]) / 2.0)
            }
        };
        let yield_min_pct = yields.first().copied();
        let yield_max_pct = yields.last().copied();

        let experimental_count = items.iter().filter(|(_, ex)| !ex.prophetic).count();
        let prophetic_count = items.iter().filter(|(_, ex)| ex.prophetic).count();
        let collapsed_family_count: usize = items
            .iter()
            .map(|(_, ex)| ex.collapsed_family_count)
            .sum();
        let raw_record_count = collapsed_family_count;

        let rep_row = &items[0].0;
        let green_solvent_rating = classify_green_solvent(&rep_row.solvent);

        let mut workup_set = BTreeSet::new();
        let mut shard_set = BTreeSet::new();
        let mut badge_set = BTreeSet::new();
        let mut tasl_set = BTreeSet::new();
        for (r, ex) in &items {
            for w in &r.workup_tags {
                workup_set.insert(w.clone());
            }
            shard_set.insert(ex.source_shard.clone());
            let badge = if ex.license.is_share_alike() {
                format!("{} (Isolated SA)", ex.license.as_str())
            } else {
                ex.license.as_str().to_string()
            };
            badge_set.insert(badge);
            tasl_set.insert(ex.attribution_tasl.clone());
        }

        let cluster_id = format!(
            "{}::{}::{:?}{}",
            t_class,
            cond_label
                .to_ascii_lowercase()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect::<String>(),
            scale_class,
            if prophetic_only { "::prophetic" } else { "" }
        );

        let stoichiometry_payload = build_stoichiometry_payload(&cluster_id, rep_row, green_solvent_rating);

        let exemplars: Vec<ReactionExemplar> = items.into_iter().map(|(_, ex)| ex).collect();

        clusters.push(TransformationClusterCard {
            cluster_id,
            transformation_class: t_class,
            condition_label: cond_label,
            scale_class,
            prophetic_only,
            representative_yield_median_pct,
            yield_min_pct,
            yield_max_pct,
            experimental_count,
            prophetic_count,
            collapsed_family_count,
            raw_record_count,
            green_solvent_rating,
            workup_tags: workup_set.into_iter().collect(),
            source_shards: shard_set.into_iter().collect(),
            license_badges: badge_set.into_iter().collect(),
            attribution_tasl: tasl_set.into_iter().collect(),
            stoichiometry_payload,
            exemplars,
        });
    }

    // Deterministic ranking:
    // 1. Verified experimental before prophetic-only quarantine
    // 2. FlaskPrep / ProcessScale before NanomoleHte
    // 3. Higher median experimental yield
    // 4. Higher collapsed family / replication support
    clusters.sort_by(|a, b| {
        a.prophetic_only
            .cmp(&b.prophetic_only)
            .then_with(|| a.scale_class.cmp(&b.scale_class))
            .then_with(|| {
                b.representative_yield_median_pct
                    .unwrap_or(-1.0)
                    .total_cmp(&a.representative_yield_median_pct.unwrap_or(-1.0))
            })
            .then_with(|| b.collapsed_family_count.cmp(&a.collapsed_family_count))
            .then_with(|| a.condition_label.cmp(&b.condition_label))
    });

    if let Some(limit) = query.limit_clusters {
        clusters.truncate(limit);
    }

    let flask_prep_clusters: Vec<TransformationClusterCard> = clusters
        .iter()
        .filter(|c| c.scale_class == ScaleClass::FlaskPrep && !c.prophetic_only)
        .cloned()
        .collect();
    let nanomole_hte_clusters: Vec<TransformationClusterCard> = clusters
        .iter()
        .filter(|c| c.scale_class == ScaleClass::NanomoleHte && !c.prophetic_only)
        .cloned()
        .collect();

    // Fetch strictly CC0 secondary literature metadata pointers (OpenAlex + OrgSynth DOI links).
    if let Some(ref cls) = norm_class
        && !cls.is_empty()
    {
        matched_classes.insert(cls.clone());
    }
    let secondary_literature_strip =
        load_secondary_literature_strip(&shards.openalex_cc0_meta, &matched_classes)?;

    Ok(ReactionLookupResponse {
        clusters,
        flask_prep_clusters,
        nanomole_hte_clusters,
        prophetic_quarantine,
        total_raw_matches,
        total_after_docdb_dedup,
        secondary_literature_strip,
        privacy_mode_used: shards.privacy_mode(),
        effective_privacy_mode: None,
        federated_audit: None,
    })
}

fn build_stoichiometry_payload(
    cluster_id: &str,
    rep: &RawReactionRow,
    green_solvent_rating: GreenSolventRating,
) -> StoichiometryTransferPayload {
    let catalyst = (!rep.catalyst.eq_ignore_ascii_case("none") && !rep.catalyst.is_empty()).then(
        || ReagentTransferItem {
            name: rep.catalyst.clone(),
            role: "catalyst".to_string(),
            equiv: rep.catalyst_equiv,
            smiles: None,
        },
    );
    let ligand =
        (!rep.ligand.eq_ignore_ascii_case("none") && !rep.ligand.is_empty()).then(|| {
            ReagentTransferItem {
                name: rep.ligand.clone(),
                role: "ligand".to_string(),
                equiv: rep.ligand_equiv,
                smiles: None,
            }
        });
    let base = (!rep.base.eq_ignore_ascii_case("none") && !rep.base.is_empty()).then(|| {
        ReagentTransferItem {
            name: rep.base.clone(),
            role: "base".to_string(),
            equiv: rep.base_equiv,
            smiles: None,
        }
    });
    let reagents: Vec<ReagentTransferItem> =
        serde_json::from_str(&rep.reagents_json).unwrap_or_default();

    StoichiometryTransferPayload {
        cluster_id: cluster_id.to_string(),
        transformation_class: rep.transformation_class.clone(),
        catalyst,
        ligand,
        base,
        reagents,
        solvent: rep.solvent.clone(),
        green_solvent_rating,
        temp_c: rep.temp_c,
        time_hours: rep.time_hours,
        atmosphere: rep.atmosphere.clone(),
        citation_id: rep.publication_id.clone(),
        citation_doi_or_patent: rep.doi_or_patent.clone(),
        license: rep.license,
        attribution_tasl: rep.attribution_tasl.clone(),
    }
}

fn split_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

struct ReactionSqlFilter<'a> {
    norm_class: Option<&'a str>,
    exclude_prophetic: bool,
    scale_filter: Option<ScaleClass>,
    max_temp_c: Option<f64>,
    norm_metal: Option<&'a str>,
    req_r_tags: &'a [String],
    req_p_tags: &'a [String],
    rxn_smiles_substrings: &'a [&'a str],
    row_limit: Option<i64>,
}

fn load_reactions_from_shard(
    conn: &Connection,
    shard_name: &str,
    filter: &ReactionSqlFilter<'_>,
) -> Result<Vec<RawReactionRow>, LookupError> {
    let mut sql = String::from(
        "SELECT record_id, source, license, attribution_tasl, transformation_class, condition_cluster,
                reaction_smiles, reactant_fg_tags, product_fg_tags, catalyst, catalyst_equiv,
                ligand, ligand_equiv, base, base_equiv, reagents_json, solvent, temp_c,
                time_hours, atmosphere, yield_pct, scale_class, scale_mmol, prophetic,
                docdb_family_id, publication_id, doi_or_patent, year, metal, workup_tags
         FROM reactions",
    );
    let mut clauses: Vec<String> = Vec::new();
    let mut bind_vals: Vec<SqlValue> = Vec::new();

    if let Some(cls) = filter.norm_class {
        bind_vals.push(SqlValue::Text(cls.to_owned()));
        let idx = bind_vals.len();
        clauses.push(format!("INSTR(LOWER(transformation_class), ?{idx}) > 0"));
    }
    if filter.exclude_prophetic {
        clauses.push("prophetic = 0".to_owned());
    }
    if let Some(scale) = filter.scale_filter {
        let clause = match scale {
            ScaleClass::FlaskPrep => "LOWER(TRIM(scale_class)) IN ('flask_prep', 'flask', 'bench')",
            ScaleClass::NanomoleHte => {
                "LOWER(TRIM(scale_class)) IN ('nanomole_hte', 'hte', 'microscale_hte')"
            }
            ScaleClass::ProcessScale => {
                "LOWER(TRIM(scale_class)) IN ('process_scale', 'process', 'pilot')"
            }
            ScaleClass::Unknown => {
                "LOWER(TRIM(scale_class)) NOT IN ('flask_prep', 'flask', 'bench', 'nanomole_hte', 'hte', 'microscale_hte', 'process_scale', 'process', 'pilot')"
            }
        };
        clauses.push(clause.to_owned());
    }
    if let Some(max_t) = filter.max_temp_c {
        bind_vals.push(SqlValue::Real(max_t));
        let idx = bind_vals.len();
        clauses.push(format!("(temp_c IS NULL OR temp_c <= ?{idx})"));
    }
    if let Some(m) = filter.norm_metal {
        bind_vals.push(SqlValue::Text(m.to_owned()));
        let idx = bind_vals.len();
        clauses.push(format!("LOWER(metal) = ?{idx}"));
    }
    for tag in filter.req_r_tags {
        bind_vals.push(SqlValue::Text(tag.clone()));
        let idx = bind_vals.len();
        clauses.push(format!("INSTR(LOWER(reactant_fg_tags), ?{idx}) > 0"));
    }
    for tag in filter.req_p_tags {
        bind_vals.push(SqlValue::Text(tag.clone()));
        let idx = bind_vals.len();
        clauses.push(format!("INSTR(LOWER(product_fg_tags), ?{idx}) > 0"));
    }
    if !filter.rxn_smiles_substrings.is_empty() {
        let mut or_parts = Vec::with_capacity(filter.rxn_smiles_substrings.len());
        for sub in filter.rxn_smiles_substrings {
            bind_vals.push(SqlValue::Text((*sub).to_owned()));
            let idx = bind_vals.len();
            or_parts.push(format!("INSTR(reaction_smiles, ?{idx}) > 0"));
        }
        clauses.push(format!("({})", or_parts.join(" OR ")));
    }

    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }
    if let Some(limit) = filter.row_limit {
        bind_vals.push(SqlValue::Integer(limit));
        let idx = bind_vals.len();
        sql.push_str(&format!(" LIMIT ?{idx}"));
    }

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(bind_vals), |row| {
        let license_raw: String = row.get(2)?;
        let scale_raw: String = row.get(21)?;
        let prophetic_int: i32 = row.get(23)?;
        Ok(RawReactionRow {
            source_shard: shard_name.to_string(),
            record_id: row.get(0)?,
            source: row.get(1)?,
            license: DataLicense::parse_tag(&license_raw),
            attribution_tasl: row.get(3)?,
            transformation_class: row.get(4)?,
            condition_cluster: row.get(5)?,
            reaction_smiles: row.get(6)?,
            reactant_fg_tags: split_csv(&row.get::<_, String>(7)?),
            product_fg_tags: split_csv(&row.get::<_, String>(8)?),
            catalyst: row.get(9)?,
            catalyst_equiv: row.get(10)?,
            ligand: row.get(11)?,
            ligand_equiv: row.get(12)?,
            base: row.get(13)?,
            base_equiv: row.get(14)?,
            reagents_json: row.get(15)?,
            solvent: row.get(16)?,
            temp_c: row.get(17)?,
            time_hours: row.get(18)?,
            atmosphere: row.get(19)?,
            yield_pct: row.get(20)?,
            scale_class: ScaleClass::parse_tag(&scale_raw),
            scale_mmol: row.get(22)?,
            prophetic: prophetic_int != 0,
            docdb_family_id: row.get(24)?,
            publication_id: row.get(25)?,
            doi_or_patent: row.get(26)?,
            year: row.get(27)?,
            metal: row.get(28)?,
            workup_tags: split_csv(&row.get::<_, String>(29)?),
        })
    })?;

    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn sanitize_external_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        trimmed.to_string()
    } else {
        String::new()
    }
}

fn load_secondary_literature_strip(
    conn: &Connection,
    matched_classes: &BTreeSet<String>,
) -> Result<Vec<OpenAlexMetaPointer>, LookupError> {
    let mut stmt = conn.prepare(
        "SELECT doi, title, journal, year, transformation_class, source_kind, badge, external_url, license
         FROM metadata_pointers
         ORDER BY year DESC, doi ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        let lic_raw: String = row.get(8)?;
        let raw_url: String = row.get(7)?;
        Ok(OpenAlexMetaPointer {
            doi: row.get(0)?,
            title: row.get(1)?,
            journal: row.get(2)?,
            year: row.get(3)?,
            transformation_class: row.get(4)?,
            source_kind: row.get(5)?,
            badge: row.get(6)?,
            external_url: sanitize_external_url(&raw_url),
            license: DataLicense::parse_tag(&lic_raw),
        })
    })?;

    let mut out = Vec::new();
    for r in rows {
        let ptr = r?;
        if matched_classes.is_empty()
            || matched_classes
                .iter()
                .any(|c| ptr.transformation_class.contains(c) || c.contains(&ptr.transformation_class))
        {
            out.push(ptr);
        }
    }
    Ok(out)
}

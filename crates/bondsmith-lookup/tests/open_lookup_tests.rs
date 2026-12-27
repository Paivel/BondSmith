use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bondsmith_lookup::{
    ByocCatalog, CompoundLookupQuery, DataLicense, EgressLruCache, FederatedAllowlist,
    FederatedGateway, FederatedTransport, GreenSolventRating, HostRateLimiter,
    IsolatedShardManager, LookupError, LookupPrivacyMode, NmrRefLookupQuery, NoveltyStatus,
    OrdCharacterizationInput, OrdComponentInput, OrdComponentRole, OrdConditionInput,
    OrdDepositLicense, OrdDepositRequest, ProvenanceRecord, ReactionLookupQuery, ScaleClass,
    ShardIsolationTier, blur_reaction_center, classify_green_solvent,
    enforce_ingestion_policy, export_verified_ord_deposit, k_anonymity_inchikey_prefix,
    lookup_compound_novelty, lookup_reference_nmr, lookup_reaction_precedents,
    materialize_seed_pack, open_in_memory_seed_pack, resolve_privacy_mode_with_env,
    strip_banned_identifiers,
};

#[derive(Debug, Default)]
struct CountingMockTransport {
    calls: AtomicUsize,
}

impl FederatedTransport for CountingMockTransport {
    fn fetch_https_json(
        &self,
        url: &url::Url,
        _payload_json: Option<&str>,
    ) -> Result<String, LookupError> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(format!(r#"{{"ok":true,"host":"{}","call":{n}}}"#, url.host_str().unwrap_or("")))
    }
}

fn unique_temp_dir(label: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bondsmith_lookup_{label}_{}_{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

// ============================================================================
// 1. Privacy & Zero-Egress Adversarial Tests
// ============================================================================

#[test]
fn strict_offline_blocks_all_egress_with_zero_transport_instantiated() {
    assert_eq!(
        resolve_privacy_mode_with_env(false, true, Some("1")),
        LookupPrivacyMode::StrictOffline
    );
    assert_eq!(
        resolve_privacy_mode_with_env(true, true, None),
        LookupPrivacyMode::StrictOffline
    );
    assert_eq!(
        resolve_privacy_mode_with_env(false, false, None),
        LookupPrivacyMode::StrictOffline
    );
    assert_eq!(
        resolve_privacy_mode_with_env(false, true, None),
        LookupPrivacyMode::KAnonymityAndBlurred
    );

    let tmp = unique_temp_dir("offline_audit");
    let audit_path = tmp.join("egress_audit.jsonl");
    let gw = FederatedGateway::strict_offline(Some(audit_path.clone()));
    assert_eq!(gw.mode(), LookupPrivacyMode::StrictOffline);
    assert!(!gw.has_transport_instantiated());

    let err = gw
        .execute_federated_json(
            "https://pubchem.ncbi.nlm.nih.gov/rest/pug/compound/inchikey/BSYN/JSON",
            Some(r#"{"inchikey_prefix_4":"BSYN"}"#),
        )
        .expect_err("StrictOffline must hard-block outbound egress");
    assert!(matches!(err, LookupError::EgressBlockedOffline { .. }));

    let audit_text = std::fs::read_to_string(&audit_path).expect("read audit log");
    assert!(audit_text.contains("\"decision\":\"blocked_offline\""));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn federated_allowlist_rate_limiter_cache_and_audit_log() {
    let allowlist = FederatedAllowlist::default();
    // Approved HTTPS hosts
    for ok_url in [
        "https://pubchem.ncbi.nlm.nih.gov/rest/pug/compound/name/aspirin/JSON",
        "https://www.ebi.ac.uk/chembl/api/data/molecule.json",
        "https://api.openalex.org/works/https://doi.org/10.1021/cr00039a007",
        "https://chemrxiv.org/engage/chemrxiv/public-api/v1/items",
    ] {
        assert!(allowlist.validate_url(ok_url).is_ok(), "should allow {ok_url}");
    }

    // Forbidden HTTP, IP literals, loopback, private CIDRs, unapproved domains, suffix spoofs, ports
    assert!(matches!(
        allowlist.validate_url("http://pubchem.ncbi.nlm.nih.gov/test"),
        Err(LookupError::EgressSchemeNotHttps { .. })
    ));
    for bad_ip in [
        "https://127.0.0.1/secret",
        "https://[::1]/secret",
        "https://169.254.169.254/latest/meta-data/",
        "https://10.0.0.1/internal",
        "https://localhost/api",
    ] {
        assert!(
            matches!(allowlist.validate_url(bad_ip), Err(LookupError::EgressPrivateOrIpHost { .. })),
            "expected IP/private block for {bad_ip}"
        );
    }
    for bad_host in [
        "https://evil-pubchem.ncbi.nlm.nih.gov/steal",
        "https://example.com/leak",
        "https://api.openalex.org.evil.tld/steal",
    ] {
        assert!(
            matches!(allowlist.validate_url(bad_host), Err(LookupError::EgressHostNotAllowed { .. })),
            "expected host block for {bad_host}"
        );
    }
    assert!(matches!(
        allowlist.validate_url("https://api.openalex.org:8443/works"),
        Err(LookupError::EgressUrlPolicyViolation { .. })
    ));

    // Verify LRU cache + rate limiting + append-only audit log in opt-in hybrid mode
    let tmp = unique_temp_dir("hybrid_egress");
    let cache = EgressLruCache::open_file(&tmp.join("egress_cache.sqlite"), 2, 3600).unwrap();
    let audit_path = tmp.join("egress_audit.jsonl");
    let gw = FederatedGateway::hybrid_opt_in(
        Box::new(CountingMockTransport::default()),
        cache,
        HostRateLimiter::new(2, Duration::from_secs(60)),
        Some(audit_path.clone()),
    );

    let u1 = "https://api.openalex.org/works/1";
    let u2 = "https://api.openalex.org/works/2";
    let u3 = "https://api.openalex.org/works/3";

    let r1 = gw.execute_federated_json(u1, None).unwrap();
    let r1_cached = gw.execute_federated_json(u1, None).unwrap();
    assert_eq!(r1, r1_cached, "second identical call must hit SQLite LRU cache");

    let _r2 = gw.execute_federated_json(u2, None).unwrap();
    // Third unique call within window triggers per-host rate limit
    assert!(matches!(
        gw.execute_federated_json(u3, None),
        Err(LookupError::RateLimitExceeded { .. })
    ));

    let audit_lines: Vec<String> = std::fs::read_to_string(&audit_path)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(audit_lines.len(), 3);
    assert!(audit_lines[0].contains("\"decision\":\"allowed\""));
    assert!(audit_lines[1].contains("\"decision\":\"cache_hit\""));
    assert!(audit_lines[2].contains("\"decision\":\"allowed\""));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn k_anonymity_inchikey_emits_only_4_char_prefix_and_verifies_locally() {
    let aspirin_ik = "BSYNRYMUTXBXSQ-UHFFFAOYSA-N";
    let bucket = k_anonymity_inchikey_prefix(aspirin_ik).unwrap();

    assert_eq!(bucket.prefix_4, "BSYN");
    assert_eq!(bucket.prefix_4.len(), 4);

    // Proof: neither the full InChIKey nor the 14-char connectivity layer ever leaks into outbound JSON or serialized struct!
    assert!(!bucket.outbound_payload_json.contains(aspirin_ik));
    assert!(!bucket.outbound_payload_json.contains("BSYNRYMUTXBXSQ"));
    assert!(bucket.outbound_payload_json.contains("\"inchikey_prefix_4\":\"BSYN\""));

    let serialized_bucket = serde_json::to_string(&bucket).unwrap();
    assert!(!serialized_bucket.contains("BSYNRYMUTXBXSQ"));
    assert!(!serialized_bucket.contains(aspirin_ik));

    // Local post-filter verifier works for exact and connectivity-layer matches
    assert!(bucket.matches_local_candidate(aspirin_ik, false));
    assert!(!bucket.matches_local_candidate("BSYNRYMUTXBXSQ-JTQLQIEISA-N", false));
    assert!(bucket.matches_local_candidate("BSYNRYMUTXBXSQ-JTQLQIEISA-N", true));
    assert!(!bucket.matches_local_candidate("BSYNAAAAAAAAAA-UHFFFAOYSA-N", true));

    // Malformed InChIKeys rejected
    assert!(matches!(
        k_anonymity_inchikey_prefix("BSYN-SHORT"),
        Err(LookupError::InvalidInchiKey { .. })
    ));
}

#[test]
fn blur_reaction_center_strips_proprietary_scaffold_into_dummy_points() {
    // Proprietary distal scaffold (Boc-piperidine-substituted fluorophenyl bromide + boronic acid -> biaryl product)
    let reactants = "CC(C)(C)OC(=O)N1CCC(c2cc(F)c(Br)cc2)CC1.OB(O)c1ccc(OC)cc1";
    let product = "CC(C)(C)OC(=O)N1CCC(c2cc(F)c(-c3ccc(OC)cc3)cc2)CC1";

    let preview = blur_reaction_center(reactants, product, 2).unwrap();

    assert!(preview.atoms_stripped >= 10, "distal Boc-piperidine scaffold must be stripped: {preview:?}");
    assert!(preview.atoms_retained > 0);
    assert!(
        preview.blurred_reaction_smiles.contains("[*]"),
        "severed scaffold edges must become dummy attachment points [*]: {}",
        preview.blurred_reaction_smiles
    );
    assert!(preview.blurred_reaction_smiles.contains(">>"));
    assert!(
        preview
            .reactive_center_tags
            .iter()
            .any(|t| t == "aryl_halide" || t == "boronic_acid_or_ester" || t == "biaryl_bond"),
        "expected Suzuki reactive tags, got {:?}",
        preview.reactive_center_tags
    );

    // Proof: original reaction SMILES & Boc-piperidine moiety NEVER appear in outbound_payload_json!
    assert!(!preview.outbound_payload_json.contains(reactants));
    assert!(!preview.outbound_payload_json.contains(product));
    assert!(!preview.outbound_payload_json.contains("CC(C)(C)OC(=O)N1"));
}

// ============================================================================
// 2. Legal Data License Firewall Adversarial Tests
// ============================================================================

#[test]
fn license_firewall_enforces_green_yellow_and_hard_red_invariants() {
    // HARD RED: Bulk CAS RN / Wikidata P231
    assert!(matches!(
        enforce_ingestion_policy("Wikidata", DataLicense::Cc0, false, true),
        Err(LookupError::LicenseFirewallRejected { .. })
    ));
    assert!(matches!(
        enforce_ingestion_policy("CAS Common Chemistry", DataLicense::CcByNc, false, false),
        Err(LookupError::LicenseFirewallRejected { .. })
    ));

    // HARD RED: ODbL / NMRShiftDB2
    assert!(matches!(
        enforce_ingestion_policy("NMRShiftDB2", DataLicense::Odbl, false, false),
        Err(LookupError::LicenseFirewallRejected { .. })
    ));

    // HARD RED: NP-MRD (CC BY-NC 4.0)
    assert!(matches!(
        enforce_ingestion_policy("NP-MRD", DataLicense::CcByNc, false, false),
        Err(LookupError::LicenseFirewallRejected { .. })
    ));

    // HARD RED: Paywalled publisher full-text / SI PDFs
    for publisher in ["ACS SI PDF", "Wiley FullText", "Elsevier", "RSC_SI", "Thieme"] {
        assert!(
            matches!(
                enforce_ingestion_policy(publisher, DataLicense::AllRightsReserved, true, false),
                Err(LookupError::LicenseFirewallRejected { .. })
            ),
            "publisher '{publisher}' must be hard-rejected"
        );
    }

    // YELLOW: Organic Syntheses procedure text MUST be stripped -> external DOI link only
    let orgsynth = enforce_ingestion_policy(
        "Organic Syntheses",
        DataLicense::AllRightsReserved,
        true,
        false,
    )
    .unwrap();
    assert_eq!(orgsynth.tier, ShardIsolationTier::YellowMetadataLinkOnly);
    assert!(!orgsynth.allowed_to_store_body);
    assert!(orgsynth.strip_procedure_text);
    assert_eq!(orgsynth.badge_label, "[OrgSynth Checked — External DOI]");

    // YELLOW: Europe PMC / ChemRxiv NC & ND demoted to metadata link-only; CC BY allowed
    let epmc_nc = enforce_ingestion_policy("Europe PMC OA", DataLicense::CcByNc, true, false).unwrap();
    assert_eq!(epmc_nc.tier, ShardIsolationTier::YellowMetadataLinkOnly);
    assert!(!epmc_nc.allowed_to_store_body);
    assert!(epmc_nc.strip_procedure_text);

    let chemrxiv_nd = enforce_ingestion_policy("ChemRxiv", DataLicense::CcByNd, true, false).unwrap();
    assert_eq!(chemrxiv_nd.tier, ShardIsolationTier::YellowMetadataLinkOnly);
    assert!(chemrxiv_nd.strip_procedure_text);

    let chemrxiv_by = enforce_ingestion_policy("ChemRxiv", DataLicense::CcBy4, true, false).unwrap();
    assert_eq!(chemrxiv_by.tier, ShardIsolationTier::GreenClean);
    assert!(chemrxiv_by.allowed_to_store_body);

    // YELLOW: ZINC22 directs to BYOC local loader (no bulk re-hosting)
    let zinc = enforce_ingestion_policy("ZINC22", DataLicense::Cc0, false, false).unwrap();
    assert_eq!(zinc.tier, ShardIsolationTier::YellowMetadataLinkOnly);
    assert!(!zinc.allowed_to_store_body);

    // GREEN ISOLATED SHAREALIKE: ORD (CC BY-SA 4.0) & ChEMBL (CC BY-SA 3.0)
    let ord = enforce_ingestion_policy("ORD", DataLicense::CcBySa4, true, false).unwrap();
    assert_eq!(ord.tier, ShardIsolationTier::GreenIsolatedShareAlike);
    assert_eq!(ord.target_shard_name, "ord_cc_by_sa_4.sqlite");

    let chembl = enforce_ingestion_policy("ChEMBL", DataLicense::CcBySa3, false, false).unwrap();
    assert_eq!(chembl.tier, ShardIsolationTier::GreenIsolatedShareAlike);
    assert_eq!(chembl.target_shard_name, "chembl_cc_by_sa_3.sqlite");

    // GREEN CLEAN: USPTO/Lowe, OpenAlex, SureChEMBL, BMRB, scrubbed Wikidata
    let uspto = enforce_ingestion_policy("USPTO/Lowe", DataLicense::Cc0, true, false).unwrap();
    assert_eq!(uspto.tier, ShardIsolationTier::GreenClean);
    assert_eq!(uspto.target_shard_name, "uspto_cc0.sqlite");

    // strip_banned_identifiers removes P231 and CAS RNs while preserving open primary IDs
    let mut rec = ProvenanceRecord {
        source: "Wikidata".to_string(),
        license: DataLicense::Cc0,
        attribution_tasl: "Wikidata CC0-1.0".to_string(),
        doi_or_patent: "10.1021/example".to_string(),
        inchikey: Some("BSYNRYMUTXBXSQ-UHFFFAOYSA-N".to_string()),
        pubchem_cid: Some(2244),
        chembl_id: Some("CHEMBL25".to_string()),
        docdb_family_id: Some("DOCDB-FAM-1000001".to_string()),
        extra_identifiers: BTreeMap::from([
            ("wikidata_p231".to_string(), "50-78-2".to_string()),
            ("cas_rn".to_string(), "50-78-2".to_string()),
            ("hidden_legacy_code".to_string(), "50-78-2".to_string()),
            ("wikidata_qid".to_string(), "Q18216".to_string()),
        ]),
    };
    let audit = strip_banned_identifiers(&mut rec);
    assert_eq!(audit.stripped_keys.len(), 3);
    assert!(audit.clean_provenance_valid);
    assert!(!rec.extra_identifiers.contains_key("wikidata_p231"));
    assert!(!rec.extra_identifiers.contains_key("cas_rn"));
    assert!(!rec.extra_identifiers.contains_key("hidden_legacy_code"));
    assert_eq!(rec.extra_identifiers.get("wikidata_qid").map(String::as_str), Some("Q18216"));
}

// ============================================================================
// 3. Isolated Shards, Seed Pack, DOCDB 11x->1 Dedup, Prophetic Quarantine & HTE
// ============================================================================

#[test]
fn seed_pack_materializes_isolated_readonly_shards_and_blocks_path_collision() {
    let tmp = unique_temp_dir("seed_pack");
    let (paths, stats) = materialize_seed_pack(&tmp).unwrap();

    assert!(
        stats.uspto_reactions + stats.ord_reactions >= 120,
        "expected >= 120 seed reactions, got {}",
        stats.uspto_reactions + stats.ord_reactions
    );
    assert!(
        stats.transformation_classes >= 25,
        "expected >= 25 synthesis classes, got {}",
        stats.transformation_classes
    );
    assert!(stats.reference_nmr_spectra >= 40);
    assert!(stats.openalex_metadata_pointers >= 25);

    // Open all 6 shards read-only and verify zero ATTACHed DBs
    let mgr = IsolatedShardManager::open_dir(&tmp, LookupPrivacyMode::StrictOffline).unwrap();
    mgr.verify_zero_attached_databases().unwrap();
    assert_eq!(mgr.audit_meta().len(), 6);
    assert!(mgr.audit_meta().iter().all(|m| m.read_only_handle));

    // Verify ShareAlike isolation tier is tagged strictly on ORD and ChEMBL
    let sa_shards: Vec<&str> = mgr
        .audit_meta()
        .iter()
        .filter(|m| m.isolation_tier == ShardIsolationTier::GreenIsolatedShareAlike)
        .map(|m| m.shard_name.as_str())
        .collect();
    assert_eq!(sa_shards, vec!["ord_cc_by_sa_4.sqlite", "chembl_cc_by_sa_3.sqlite"]);

    // Verify colliding ShareAlike + Clean paths are rejected at open time!
    let mut bad_paths = paths.clone();
    bad_paths.ord_cc_by_sa_4 = bad_paths.uspto_cc0.clone();
    assert!(matches!(
        IsolatedShardManager::open_paths(bad_paths, LookupPrivacyMode::StrictOffline),
        Err(LookupError::ShardIsolationViolation { .. })
    ));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn reactions_lookup_dedups_docdb_11x_to_1_quarantines_prophetic_and_separates_hte() {
    let shards = open_in_memory_seed_pack(LookupPrivacyMode::StrictOffline).unwrap();

    // Query all Suzuki-Miyaura precedents (including prophetic + HTE)
    let resp = lookup_reaction_precedents(
        &shards,
        &ReactionLookupQuery {
            transformation_class: Some("suzuki_miyaura".to_string()),
            include_share_alike_shards: true,
            ..Default::default()
        },
    )
    .unwrap();

    // 1. Verify DOCDB 11x -> 1 family collapse on DOCDB-FAM-52849102!
    let dup_exemplar = resp
        .clusters
        .iter()
        .flat_map(|c| c.exemplars.iter())
        .find(|ex| ex.docdb_family_id == "DOCDB-FAM-52849102")
        .expect("DOCDB-FAM-52849102 canonical exemplar must exist");
    assert_eq!(
        dup_exemplar.collapsed_family_count, 11,
        "11 duplicate patent filings must collapse into 1 canonical family with count=11"
    );
    assert_eq!(dup_exemplar.collapsed_publications.len(), 11);
    assert!(resp.total_raw_matches >= resp.total_after_docdb_dedup + 10);

    // 2. Verify Flask-Scale Preps are cleanly separated from Nanomole HTE Screens!
    assert!(!resp.flask_prep_clusters.is_empty());
    assert!(!resp.nanomole_hte_clusters.is_empty());
    assert!(
        resp.flask_prep_clusters
            .iter()
            .all(|c| c.scale_class == ScaleClass::FlaskPrep && !c.prophetic_only)
    );
    assert!(
        resp.nanomole_hte_clusters
            .iter()
            .all(|c| c.scale_class == ScaleClass::NanomoleHte && !c.prophetic_only)
    );

    // 3. Verify Prophetic Claim Quarantine (ranked after experimental, excluded when exclude_prophetic=true)
    assert_eq!(resp.prophetic_quarantine.len(), 1);
    assert!(resp.prophetic_quarantine[0].prophetic);
    assert!(resp.prophetic_quarantine[0].yield_pct.is_none());
    assert!(
        resp.clusters.last().unwrap().prophetic_only,
        "prophetic-only cluster must rank strictly behind verified experimental clusters"
    );

    // 4. Verify [Send to Stoichiometry] payload and [OrgSynth Checked — External DOI] strip
    let top_cluster = &resp.flask_prep_clusters[0];
    assert!(top_cluster.stoichiometry_payload.catalyst.is_some());
    assert!(!top_cluster.stoichiometry_payload.solvent.is_empty());
    assert!(
        resp.secondary_literature_strip
            .iter()
            .any(|p| p.badge == "[OrgSynth Checked — External DOI]"),
        "expected OrgSynth external DOI link in secondary strip"
    );
    assert!(
        resp.secondary_literature_strip
            .iter()
            .all(|p| p.license == DataLicense::Cc0)
    );

    // 5. Verify filters: exclude_prophetic + green_solvent_only + FlaskPrep
    let green_resp = lookup_reaction_precedents(
        &shards,
        &ReactionLookupQuery {
            transformation_class: Some("suzuki_miyaura".to_string()),
            exclude_prophetic: true,
            green_solvent_only: true,
            scale_filter: Some(ScaleClass::FlaskPrep),
            include_share_alike_shards: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(green_resp.prophetic_quarantine.is_empty());
    assert!(green_resp.nanomole_hte_clusters.is_empty());
    assert!(!green_resp.flask_prep_clusters.is_empty());
    assert!(
        green_resp
            .clusters
            .iter()
            .all(|c| c.green_solvent_rating == GreenSolventRating::Recommended)
    );

    // Verify solvent classifier distinguishes 2-MeTHF (Recommended) vs THF (Problematic) vs DMF (Hazardous)
    assert_eq!(classify_green_solvent("2-MeTHF/H2O (4:1)"), GreenSolventRating::Recommended);
    assert_eq!(classify_green_solvent("THF"), GreenSolventRating::Problematic);
    assert_eq!(classify_green_solvent("DMF/H2O (5:1)"), GreenSolventRating::Hazardous);
    assert_eq!(classify_green_solvent("DCE"), GreenSolventRating::HighlyHazardous);
}

// ============================================================================
// 4. Compound Novelty, Connectivity Layer, BYOC .sdf/.smi Isolation & NMR Overlay
// ============================================================================

#[test]
fn compound_novelty_and_byoc_sdf_smi_isolation() {
    let tmp = unique_temp_dir("byoc_iso");
    let (paths, _) = materialize_seed_pack(&tmp).unwrap();
    let mut shards = IsolatedShardManager::open_dir(&tmp, LookupPrivacyMode::StrictOffline).unwrap();

    // Attach BYOC in a physically separate SQLite file
    let byoc_path = tmp.join("byoc_user_catalog.sqlite");
    let byoc = ByocCatalog::open_file(&byoc_path).unwrap();

    // Import .smi with an accidental CAS RN in the 3rd column (must be stripped!)
    let smi_data = "\
SMILES\tCATALOG_ID\tINCHIKEY\tSUPPLIER\tNAME\tSTOCK_STATUS\tPRICE_USD
CC(=O)Oc1ccccc1C(=O)O\tZINC-LOCAL-001\tBSYNRYMUTXBXSQ-UHFFFAOYSA-N\tEnamine-Local\tAspirin-BuildingBlock\tin_stock\t12.50
COc1ccc(Br)cc1\tINTERNAL-002\t104-92-7\tInternal-Inventory\t4-Bromoanisole\tin_stock\t4.00
";
    let smi_summary = byoc.import_smi_str("local.smi", "Local", smi_data).unwrap();
    assert_eq!(smi_summary.records_imported, 2);
    assert_eq!(smi_summary.cas_fields_stripped, 1);

    // Import .sdf with hostile CAS_RN & WIKIDATA_P231 fields (must be stripped!)
    let sdf_data = "\
NovelLead01
  BondSmith  3D

  1  0  0  0  0  0            999 V2000
    0.0000    0.0000    0.0000 C   0  0  0  0  0  0  0  0  0  0  0  0
M  END
> <CATALOG_ID>
ZINC22-BYOC-999

> <SMILES>
COc1ccc(-c2ccc(C#N)cc2)cc1

> <INCHIKEY>
NQUKQXWZQJQZQA-UHFFFAOYSA-N

> <CAS_RN>
50-78-2

> <WIKIDATA_P231>
50-78-2

> <SUPPLIER>
ChemBridge-BYOC

> <PRICE_USD>
45.00

$$$$
";
    let sdf_summary = byoc.import_sdf_str("local.sdf", "Local", sdf_data).unwrap();
    assert_eq!(sdf_summary.records_imported, 1);
    assert_eq!(sdf_summary.cas_fields_stripped, 2);

    // Confirm BYOC file path is physically distinct from ChEMBL/ORD ShareAlike shards
    paths.verify_separation(Some(&byoc_path)).unwrap();
    shards.attach_byoc(byoc).unwrap();

    // 1. Exact novelty lookup on Aspirin: finds SureChEMBL + ChEMBL (CC BY-SA 3.0) + BYOC
    let aspirin = lookup_compound_novelty(
        &shards,
        &CompoundLookupQuery {
            inchikey: Some("BSYNRYMUTXBXSQ-UHFFFAOYSA-N".to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(aspirin.novelty_status, NoveltyStatus::ExactPriorArtFound);
    assert!(aspirin.patent_family_count >= 100);
    assert_eq!(aspirin.earliest_priority_year, Some(1900));
    let chembl = aspirin.chembl_summary.expect("expected ChEMBL summary");
    assert_eq!(chembl.chembl_id, "CHEMBL25");
    assert_eq!(chembl.license, DataLicense::CcBySa3);
    assert_eq!(aspirin.byoc_hits.len(), 1);
    assert_eq!(aspirin.byoc_hits[0].catalog_id, "ZINC-LOCAL-001");
    // Ensure ZERO CAS links exist
    assert!(aspirin.external_links.iter().all(|l| !l.id_type.to_ascii_lowercase().contains("cas")));

    // 2. Connectivity-layer match (novel R-enantiomer / salt sharing Ibuprofen connectivity HEFNNWSXXWATRW)
    let r_ibuprofen = lookup_compound_novelty(
        &shards,
        &CompoundLookupQuery {
            inchikey: Some("HEFNNWSXXWATRW-SECBINFHSA-N".to_string()),
            include_connectivity_layer_matches: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r_ibuprofen.novelty_status, NoveltyStatus::ConnectivityLayerMatchOnly);
    assert!(!r_ibuprofen.surechembl_hits.is_empty());

    // 3. Truly novel molecule
    let novel = lookup_compound_novelty(
        &shards,
        &CompoundLookupQuery {
            inchikey: Some("ZZZZZZZZZZZZZZ-YYYYYYYYYY-N".to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(novel.novelty_status, NoveltyStatus::NoLocalPriorArtFound);

    // 4. Attempting to attach a BYOC catalog pointing to the ChEMBL ShareAlike file MUST FAIL!
    let bad_byoc = ByocCatalog::open_file(&tmp.join("chembl_cc_by_sa_3.sqlite")).unwrap();
    let bad_paths_check = paths.verify_separation(bad_byoc.path());
    assert!(matches!(bad_paths_check, Err(LookupError::ShardIsolationViolation { .. })));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn reference_nmr_lookup_returns_overlay_spec_for_active_fid() {
    let shards = open_in_memory_seed_pack(LookupPrivacyMode::StrictOffline).unwrap();

    // Lookup by InChIKey + 1H nucleus
    let resp = lookup_reference_nmr(
        &shards,
        &NmrRefLookupQuery {
            inchikey: Some("NQUKQXWZQJQZQA-UHFFFAOYSA-N".to_string()),
            nucleus: Some("1H".to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(resp.overlays.len(), 1);
    let ov = &resp.overlays[0];
    assert_eq!(ov.nucleus, "1H");
    assert_eq!(ov.solvent, "CDCl3");
    assert_eq!(ov.license, DataLicense::CcBy4);
    assert!(!ov.peaks.is_empty());
    assert!(ov.overlay_disclaimer.contains("BMRB"));

    // Peak-list matching search (Caffeine 1H shifts: 7.51, 3.99, 3.58, 3.40)
    let peak_resp = lookup_reference_nmr(
        &shards,
        &NmrRefLookupQuery {
            nucleus: Some("1H".to_string()),
            target_peaks_ppm: vec![7.50, 4.00, 3.58, 3.41],
            ppm_tolerance: Some(0.05),
            limit: Some(3),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!peak_resp.overlays.is_empty());
    assert_eq!(peak_resp.overlays[0].compound_name, "Caffeine");
    assert_eq!(peak_resp.overlays[0].match_score, Some(1.0));
}

// ============================================================================
// 5. Verified SI-to-ORD Deposit Exporter & PII Scrubbing Tests
// ============================================================================

#[test]
fn ord_export_enforces_embargo_scrubs_local_paths_and_pii_and_hashes_bundle() {
    let fake_nmr_sha = "a".repeat(64);
    let req = OrdDepositRequest {
        reaction_id: "BS-EXP-2026-042".to_string(),
        title: "Suzuki coupling from /Users/alice/lab_notebook/exp42.cdx (CAS 50-78-2)".to_string(),
        components: vec![
            OrdComponentInput {
                name: "4-bromobenzonitrile".to_string(),
                smiles: "Brc1ccc(C#N)cc1".to_string(),
                inchikey: Some("GJKZLQZQKAKYQK-UHFFFAOYSA-N".to_string()),
                role: OrdComponentRole::Reactant,
                equiv: Some(1.0),
                amount_mmol: Some(2.0),
                volume_ml: None,
            },
            OrdComponentInput {
                name: "4-methoxyphenylboronic acid".to_string(),
                smiles: "OB(O)c1ccc(OC)cc1".to_string(),
                inchikey: Some("YMQZHGVBHUUBOD-UHFFFAOYSA-N".to_string()),
                role: OrdComponentRole::Reactant,
                equiv: Some(1.2),
                amount_mmol: Some(2.4),
                volume_ml: None,
            },
            OrdComponentInput {
                name: "4'-methoxy-[1,1'-biphenyl]-4-carbonitrile".to_string(),
                smiles: "COc1ccc(-c2ccc(C#N)cc2)cc1".to_string(),
                inchikey: Some("NQUKQXWZQJQZQA-UHFFFAOYSA-N".to_string()),
                role: OrdComponentRole::Product,
                equiv: None,
                amount_mmol: Some(1.82),
                volume_ml: None,
            },
        ],
        yield_pct: Some(91.0),
        conditions: OrdConditionInput {
            temperature_c: Some(75.0),
            time_hours: Some(6.0),
            atmosphere: Some("NITROGEN".to_string()),
            stirring_rpm: Some(500),
            pressure_atm: Some(1.0),
        },
        characterization: OrdCharacterizationInput {
            nmredata_sha256: Some(fake_nmr_sha.clone()),
            nmr_nuclei: vec!["1H".to_string(), "13C".to_string()],
            nmr_solvent: Some("CDCl3".to_string()),
            hrms_verified: true,
            hrms_formula: Some("C14H11NO".to_string()),
            hrms_calc_mz: Some(210.0913),
            hrms_found_mz: Some(210.0915),
        },
        doi_or_preprint: None,
        depositor_license: OrdDepositLicense::CcBySa4,
        embargo_until_doi: true,
        allow_depositor_email: false,
        depositor_email: Some("alice.chemist@secretpharma.example".to_string()),
        notes: Some(
            "Raw FID stored at /gpfs/commons/home/alice/fid/10 and C:\\Users\\alice\\data.fid; contact alice.chemist@secretpharma.example"
                .to_string(),
        ),
    };

    let bundle = export_verified_ord_deposit(&req).unwrap();

    // Embargo enforced when DOI is absent
    assert!(bundle.embargo_until_doi);
    assert!(!bundle.ready_for_public_submission);
    assert_eq!(bundle.schema_version, "ord-schema-v0.3");
    assert_eq!(bundle.ord_json_sha256.len(), 64);
    assert_eq!(bundle.manifest_sha256.len(), 64);
    assert_eq!(bundle.bundle_sha256.len(), 64);

    // Proof: ALL local paths, unapproved emails, and CAS RNs are completely absent from output JSON!
    let ord_text = serde_json::to_string(&bundle.ord_reaction_json).unwrap();
    assert!(!ord_text.contains("/Users/alice"));
    assert!(!ord_text.contains("/gpfs/commons"));
    assert!(!ord_text.contains("C:\\\\Users\\\\alice"));
    assert!(!ord_text.contains("alice.chemist@secretpharma.example"));
    assert!(!ord_text.contains("50-78-2"));
    assert!(bundle.pii_redactions_applied.len() >= 5);

    // Now supply a DOI and opt-in email -> embargo lifts & email retained
    let mut req_ready = req;
    req_ready.doi_or_preprint = Some("10.26434/chemrxiv-2026-00042".to_string());
    req_ready.allow_depositor_email = true;
    let ready_bundle = export_verified_ord_deposit(&req_ready).unwrap();
    assert!(ready_bundle.ready_for_public_submission);
    let ready_text = serde_json::to_string(&ready_bundle.ord_reaction_json).unwrap();
    assert!(ready_text.contains("alice.chemist@secretpharma.example"));
    assert!(ready_text.contains("10.26434/chemrxiv-2026-00042"));
}

#[test]
fn blur_reaction_center_handles_amide_and_buchwald_scaffolds_and_feeds_reaction_lookup() {
    let shards = open_in_memory_seed_pack(LookupPrivacyMode::StrictOffline).unwrap();

    // Proprietary indole-bearing carboxylic acid + morpholine -> amide
    let amide_preview = blur_reaction_center(
        "O=C(O)CCCc1c[nH]c2ccc(OC)cc12.C1COCCN1",
        "O=C(CCCc1c[nH]c2ccc(OC)cc12)N1CCOCC1",
        2,
    )
    .unwrap();
    assert!(amide_preview.atoms_stripped >= 6);
    assert!(amide_preview.blurred_reaction_smiles.contains("[*]"));
    assert!(
        amide_preview
            .reactive_center_tags
            .iter()
            .any(|t| t == "carboxylic_acid" || t == "amide")
    );

    // Query reaction precedents using ONLY the blurred reaction center SMILES + green solvent filter
    let resp = lookup_reaction_precedents(
        &shards,
        &ReactionLookupQuery {
            blurred_center_smiles: Some(amide_preview.blurred_reaction_smiles),
            green_solvent_only: true,
            exclude_prophetic: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!resp.flask_prep_clusters.is_empty());
    assert!(
        resp.flask_prep_clusters
            .iter()
            .any(|c| c.transformation_class == "amide_coupling")
    );

    // Verify metal_filter & max_temp_c filtering
    let cu_room_temp = lookup_reaction_precedents(
        &shards,
        &ReactionLookupQuery {
            metal_filter: Some("Cu".to_string()),
            max_temp_c: Some(30.0),
            exclude_prophetic: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!cu_room_temp.flask_prep_clusters.is_empty());
    assert!(
        cu_room_temp
            .flask_prep_clusters
            .iter()
            .all(|c| c.stoichiometry_payload.temp_c.unwrap_or(0.0) <= 30.0)
    );
}

#[test]
fn ord_export_rejects_invalid_requests_and_cache_evicts_lru() {
    // Invalid yield (>100) rejected
    let bad_req = OrdDepositRequest {
        reaction_id: "BAD-01".to_string(),
        title: "Invalid yield".to_string(),
        components: vec![
            OrdComponentInput {
                name: "r".to_string(),
                smiles: "CCBr".to_string(),
                inchikey: None,
                role: OrdComponentRole::Reactant,
                equiv: Some(1.0),
                amount_mmol: Some(1.0),
                volume_ml: None,
            },
            OrdComponentInput {
                name: "p".to_string(),
                smiles: "CCO".to_string(),
                inchikey: None,
                role: OrdComponentRole::Product,
                equiv: None,
                amount_mmol: Some(1.0),
                volume_ml: None,
            },
        ],
        yield_pct: Some(140.0),
        conditions: OrdConditionInput::default(),
        characterization: OrdCharacterizationInput::default(),
        doi_or_preprint: None,
        depositor_license: OrdDepositLicense::Cc0,
        embargo_until_doi: false,
        allow_depositor_email: false,
        depositor_email: None,
        notes: None,
    };
    assert!(matches!(
        export_verified_ord_deposit(&bad_req),
        Err(LookupError::InvalidExportRequest { .. })
    ));

    // Invalid nmredata_sha256 rejected
    let mut bad_sha_req = bad_req;
    bad_sha_req.yield_pct = Some(85.0);
    bad_sha_req.characterization.nmredata_sha256 = Some("not-a-valid-sha256".to_string());
    assert!(matches!(
        export_verified_ord_deposit(&bad_sha_req),
        Err(LookupError::InvalidExportRequest { .. })
    ));

    // EgressLruCache enforces max_entries eviction
    let cache = EgressLruCache::open_in_memory(2, 3600).unwrap();
    cache.put("k1", "api.openalex.org", "v1").unwrap();
    cache.put("k2", "api.openalex.org", "v2").unwrap();
    cache.put("k3", "api.openalex.org", "v3").unwrap();
    assert_eq!(cache.len().unwrap(), 2);
}

#[test]
fn python_etl_shards_open_and_query_cleanly_in_rust() {
    let tmp = unique_temp_dir("py_rust_interop");
    let raw_dir = tmp.join("raw");
    let out_dir = tmp.join("pack");
    std::fs::create_dir_all(&raw_dir).unwrap();

    let bulk_jsonl = [
        r#"{"record_id":"PY-USPTO-1","source":"USPTO/Lowe","license":"CC0-1.0","transformation_class":"suzuki_miyaura","condition_cluster":"Pd(dppf)Cl2 / K2CO3","reaction_smiles":"Brc1ccccc1.OB(O)c1ccccc1>>c1ccc(-c2ccccc2)cc1","yield_pct":90.0,"docdb_family_id":"DOCDB-INTEROP-1","publication_id":"US9999001B2","year":2019,"P231":"50-78-2"}"#,
        r#"{"record_id":"PY-ORD-1","source":"ORD","license":"CC-BY-SA-4.0","transformation_class":"suzuki_miyaura","condition_cluster":"XPhos Pd G3 HTE","reaction_smiles":"Clc1ccccn1.OB(O)c1ccccc1>>c1ccc(-c2ccccn2)cc1","yield_pct":84.0,"scale_mmol":0.002,"docdb_family_id":"ord-interop-1","publication_id":"ord-interop-1","year":2023}"#,
        r#"{"source":"ChEMBL","license":"CC-BY-SA-3.0","chembl_id":"CHEMBL25","inchikey":"BSYNRYMUTXBXSQ-UHFFFAOYSA-N","smiles":"CC(=O)Oc1ccccc1C(=O)O","preferred_name":"Aspirin","max_phase":4.0,"target_count":214,"bioactivity_count":1850,"pubchem_cid":2244}"#,
        r#"{"source":"SureChEMBL","license":"CC-BY-4.0","surechembl_id":"SCHEMBL1242","inchikey":"BSYNRYMUTXBXSQ-UHFFFAOYSA-N","smiles":"CC(=O)Oc1ccccc1C(=O)O","preferred_name":"Aspirin","docdb_family_id":"DOCDB-ASP","patent_id":"US644077A","priority_year":1900,"patent_family_count":142}"#,
        r#"{"source":"BMRB","license":"CC-BY-4.0","spectrum_id":"BMRB-INTEROP-1","compound_name":"Benzene","inchikey":"UHOVQNZJYSORNB-UHFFFAOYSA-N","smiles":"c1ccccc1","nucleus":"1H","solvent":"CDCl3","frequency_mhz":500.0,"peaks":[{"ppm":7.36,"multiplicity":"s","j_hz":[],"integration":6.0}],"source_id":"bmse000801","source_doi":"10.13018/BMSE000801"}"#,
        r#"{"source":"Organic Syntheses","license":"All-Rights-Reserved","doi":"10.15227/orgsyn.090.0251","title":"Checked Suzuki","journal":"Organic Syntheses","year":2013,"transformation_class":"suzuki_miyaura","procedure_text":"MUST BE STRIPPED"}"#,
        r#"{"source":"NMRShiftDB2","license":"ODbL-1.0","spectrum_id":"BANNED-ODBL"}"#,
    ]
    .join("\n");
    std::fs::write(raw_dir.join("bulk.jsonl"), bulk_jsonl).unwrap();

    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/open_lookup_etl/build_bench_pack.py");
    let status = std::process::Command::new("python3")
        .arg(&script)
        .arg("--input-dir")
        .arg(&raw_dir)
        .arg("--output-dir")
        .arg(&out_dir)
        .status()
        .expect("run Python build_bench_pack.py");
    assert!(status.success(), "Python ETL CLI failed");

    let mgr = IsolatedShardManager::open_dir(&out_dir, LookupPrivacyMode::StrictOffline).unwrap();
    mgr.verify_zero_attached_databases().unwrap();

    let rxn = lookup_reaction_precedents(
        &mgr,
        &ReactionLookupQuery {
            transformation_class: Some("suzuki_miyaura".to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rxn.flask_prep_clusters.len(), 1);
    assert_eq!(rxn.nanomole_hte_clusters.len(), 1);
    assert_eq!(rxn.secondary_literature_strip.len(), 1);
    assert_eq!(
        rxn.secondary_literature_strip[0].badge,
        "[OrgSynth Checked — External DOI]"
    );

    let comp = lookup_compound_novelty(
        &mgr,
        &CompoundLookupQuery {
            inchikey: Some("BSYNRYMUTXBXSQ-UHFFFAOYSA-N".to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(comp.novelty_status, NoveltyStatus::ExactPriorArtFound);
    assert!(comp.chembl_summary.is_some());

    let nmr = lookup_reference_nmr(
        &mgr,
        &NmrRefLookupQuery {
            inchikey: Some("UHOVQNZJYSORNB-UHFFFAOYSA-N".to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(nmr.overlays.len(), 1);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn nmr_ref_normalizes_unicode_solvents_and_keeps_inchikey_matches_despite_name_alias() {
    use bondsmith_lookup::normalize_solvent_token;

    assert_eq!(normalize_solvent_token("CDCl₃"), normalize_solvent_token("CDCl3"));
    assert_eq!(normalize_solvent_token("DMSO-d₆"), normalize_solvent_token("DMSO-d6"));
    assert_eq!(normalize_solvent_token("D₂O"), normalize_solvent_token("D2O"));

    let shards = open_in_memory_seed_pack(LookupPrivacyMode::StrictOffline).unwrap();

    // Unicode solvent `CDCl₃` must match `CDCl3` records; mismatched synonym must NOT reject exact InChIKey match!
    let resp = lookup_reference_nmr(
        &shards,
        &NmrRefLookupQuery {
            inchikey: Some("NQUKQXWZQJQZQA-UHFFFAOYSA-N".to_string()),
            compound_name: Some("totally-different-internal-code-name".to_string()),
            nucleus: Some("¹H".to_string()),
            solvent: Some("CDCl₃".to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(resp.overlays.len(), 1);
    assert_eq!(resp.overlays[0].solvent, "CDCl3");

    // Without InChIKey, compound_name filter still applies.
    let miss = lookup_reference_nmr(
        &shards,
        &NmrRefLookupQuery {
            compound_name: Some("nonexistent-compound-xyz".to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(miss.overlays.is_empty());
}

#[test]
fn reactions_supports_3part_smiles_and_never_dumps_all_rows_on_zero_derived_tags() {
    let shards = open_in_memory_seed_pack(LookupPrivacyMode::StrictOffline).unwrap();

    // 3-part A>B>C reaction SMILES derives Suzuki reactive center tags and matches Suzuki clusters.
    let suzuki_3part = lookup_reaction_precedents(
        &shards,
        &ReactionLookupQuery {
            reaction_smiles: Some(
                "Brc1ccc(C#N)cc1.OB(O)c1ccc(OC)cc1>[Pd]>COc1ccc(-c2ccc(C#N)cc2)cc1".to_string(),
            ),
            exclude_prophetic: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        suzuki_3part
            .clusters
            .iter()
            .any(|c| c.transformation_class == "suzuki_miyaura")
    );

    // Zero-derived-tag reaction SMILES with no class/FG tags must NOT dump the entire DB.
    let no_dump = lookup_reaction_precedents(
        &shards,
        &ReactionLookupQuery {
            reaction_smiles: Some("CCCCCCCCCC>>CCCCCCCCCC".to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        no_dump.clusters.is_empty(),
        "expected 0 clusters for non-matching 0-tag reaction SMILES, got {}",
        no_dump.clusters.len()
    );

    // Invalid reaction SMILES yielding 0 derived tags must also return 0 instead of dumping all rows.
    let invalid_rxn = lookup_reaction_precedents(
        &shards,
        &ReactionLookupQuery {
            reaction_smiles: Some("not-a-valid-smiles-string".to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(invalid_rxn.clusters.is_empty());
}

#[test]
fn compound_smiles_resolves_from_chembl_and_skips_corrupt_inchikeys() {
    let tmp = unique_temp_dir("compound_chembl_smiles");
    let _ = materialize_seed_pack(&tmp).unwrap();

    // Insert a ChEMBL-only compound (not in SureChEMBL) AND a corrupt SureChEMBL row with same SMILES.
    {
        let sc = rusqlite::Connection::open(tmp.join("surechembl_cc_by_4.sqlite")).unwrap();
        sc.execute(
            "INSERT INTO patent_compounds (record_id, inchikey, connectivity_layer, smiles, preferred_name, surechembl_id, pubchem_cid, docdb_family_id, patent_id, priority_year, patent_family_count, license, attribution_tasl)
             VALUES ('CORRUPT-1', 'BAD_SHORT', 'BAD', 'C1CC1C(=O)Nc2ccccc2', 'CorruptRow', 'SCHEMBL0', NULL, 'DOCDB-0', 'US0', 2020, 1, 'CC-BY-4.0', 'SureChEMBL')",
            [],
        )
        .unwrap();

        let ch = rusqlite::Connection::open(tmp.join("chembl_cc_by_sa_3.sqlite")).unwrap();
        ch.execute(
            "INSERT INTO chembl_compounds (chembl_id, inchikey, connectivity_layer, smiles, preferred_name, max_phase, target_count, bioactivity_count, top_target_summary, pubchem_cid, license, attribution_tasl)
             VALUES ('CHEMBL777777', 'ABCDEFGHIJKLMN-UHFFFAOYSA-N', 'ABCDEFGHIJKLMN', 'C1CC1C(=O)Nc2ccccc2', 'CyclopropylAnilide', 2.0, 5, 12, 'Kinase', 987654, 'CC-BY-SA-3.0', 'ChEMBL')",
            [],
        )
        .unwrap();
    }

    let shards = IsolatedShardManager::open_dir(&tmp, LookupPrivacyMode::StrictOffline).unwrap();
    let resp = lookup_compound_novelty(
        &shards,
        &CompoundLookupQuery {
            smiles: Some("C1CC1C(=O)Nc2ccccc2".to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        resp.query_inchikey.as_deref(),
        Some("ABCDEFGHIJKLMN-UHFFFAOYSA-N")
    );
    assert_eq!(resp.connectivity_layer.as_deref(), Some("ABCDEFGHIJKLMN"));
    assert_eq!(
        resp.chembl_summary.as_ref().map(|c| c.chembl_id.as_str()),
        Some("CHEMBL777777")
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn ord_export_hardens_atmosphere_doi_validation_spaced_paths_cas_prefixes_and_reaction_id() {
    let base_req = OrdDepositRequest {
        reaction_id: "EXP /Users/alice/My Lab/run 1 (CAS:50-78-2)".to_string(),
        title: "Coupling saved at /Volumes/Chem Drive/Lab Data/exp 9.cdx; ref 50-78-2.".to_string(),
        components: vec![
            OrdComponentInput {
                name: "substrate".to_string(),
                smiles: "Brc1ccccc1".to_string(),
                inchikey: None,
                role: OrdComponentRole::Reactant,
                equiv: Some(1.0),
                amount_mmol: Some(1.0),
                volume_ml: None,
            },
            OrdComponentInput {
                name: "product".to_string(),
                smiles: "c1ccc(-c2ccccc2)cc1".to_string(),
                inchikey: None,
                role: OrdComponentRole::Product,
                equiv: None,
                amount_mmol: Some(0.9),
                volume_ml: None,
            },
        ],
        yield_pct: Some(90.0),
        conditions: OrdConditionInput {
            temperature_c: Some(60.0),
            time_hours: Some(4.0),
            atmosphere: Some("ARGON".to_string()),
            stirring_rpm: None,
            pressure_atm: None, // atmosphere MUST still be emitted!
        },
        characterization: OrdCharacterizationInput::default(),
        doi_or_preprint: Some("TBD-not-a-doi".to_string()),
        depositor_license: OrdDepositLicense::Cc0,
        embargo_until_doi: true,
        allow_depositor_email: true, // Even when true, emails in notes MUST be scrubbed!
        depositor_email: Some("depositor@uni.edu".to_string()),
        notes: Some(
            "See ~/Lab Notebook/run 1.fid; /mnt/shared drive/spec.fid; D:\\My Lab\\fid 2.zip; CAS:50-78-2 and 50-78-2. Email colleague@secret.org"
                .to_string(),
        ),
    };

    let bundle = export_verified_ord_deposit(&base_req).unwrap();

    // 1. Invalid DOI keeps embargo locked!
    assert!(
        !bundle.ready_for_public_submission,
        "invalid DOI syntax must NOT lift embargo"
    );

    // 2. Atmosphere emitted even when pressure_atm is None!
    assert_eq!(
        bundle.ord_reaction_json["conditions"]["pressure"]["atmosphere"]["type"].as_str(),
        Some("ARGON")
    );
    assert!(bundle.ord_reaction_json["conditions"]["pressure"].get("setpoint").is_none());

    // 3. reaction_id, spaced paths, /Volumes, /mnt, ~/, D:\, CAS prefixes/punctuation, and notes email ALL scrubbed!
    let full_text = format!(
        "{}\n{}",
        serde_json::to_string(&bundle.ord_reaction_json).unwrap(),
        serde_json::to_string(&bundle.nmredata_manifest_json).unwrap()
    );
    for forbidden in [
        "/Users/alice",
        "My Lab",
        "/Volumes/Chem Drive",
        "Lab Data",
        "~/Lab Notebook",
        "/mnt/shared drive",
        "D:\\\\My Lab",
        "50-78-2",
        "colleague@secret.org",
    ] {
        assert!(
            !full_text.contains(forbidden),
            "forbidden token '{forbidden}' leaked into ORD output: {full_text}"
        );
    }
    // Opt-in depositor email IS retained in provenance, while notes email is redacted.
    assert_eq!(
        bundle.ord_reaction_json["provenance"]["record_created"]["person"]["email"].as_str(),
        Some("depositor@uni.edu")
    );
    assert!(!bundle.reaction_id.contains("/Users/alice"));
    assert!(!bundle.reaction_id.contains("50-78-2"));

    // 4. Valid https://doi.org/10.xxxx/... lifts embargo!
    let mut valid_req = base_req;
    valid_req.doi_or_preprint = Some("https://doi.org/10.1021/jacs.5b00001".to_string());
    let ready = export_verified_ord_deposit(&valid_req).unwrap();
    assert!(ready.ready_for_public_submission);
}

// ============================================================================
// Fixer 4 Regression Tests (BH4-P0/P1/P2 + BH7-P0-2)
// ============================================================================

#[test]
fn bh4_p0_1_smiles_utf8_ring_and_bracket_no_panic() {
    for bad in ["C%é", "C%1é", "[é]", "[13é]", "[éH2]", "C1CCC%é1"] {
        let res = blur_reaction_center(bad, "CC", 2);
        assert!(
            matches!(res, Err(LookupError::InvalidSmiles { .. })),
            "expected InvalidSmiles for `{bad}`, got {res:?}"
        );
    }
}

#[derive(Debug, Default)]
struct RecordingFederatedTransport {
    requests: std::sync::Mutex<Vec<(String, Option<String>, bool)>>,
}

impl RecordingFederatedTransport {
    fn snapshot(&self) -> Vec<(String, Option<String>, bool)> {
        self.requests.lock().unwrap().clone()
    }
}

impl FederatedTransport for RecordingFederatedTransport {
    fn fetch_https_json(
        &self,
        url: &url::Url,
        payload_json: Option<&str>,
    ) -> Result<String, LookupError> {
        self.requests.lock().unwrap().push((
            url.as_str().to_owned(),
            payload_json.map(str::to_owned),
            false,
        ));
        let host = url.host_str().unwrap_or("");
        if host == "pubchem.ncbi.nlm.nih.gov" {
            if url.as_str().contains("/compound/name/CCO/") {
                return Err(LookupError::TransportError {
                    message: "HTTP 404".to_owned(),
                });
            }
            Ok(r#"{"PropertyTable":{"Properties":[{"CID":2244,"MolecularFormula":"C9H8O4","MolecularWeight":"180.16","ConnectivitySMILES":"CC(=O)OC1=CC=CC=C1C(=O)O","InChIKey":"BSYNRYMUTXBXSQ-UHFFFAOYSA-N","IUPACName":"2-acetyloxybenzoic acid","Title":"Aspirin"}]}}"#.to_owned())
        } else if host == "www.ebi.ac.uk" {
            if url.as_str().contains("offset=100") {
                Ok(r#"{"page_meta":{"limit":50,"offset":100,"total_count":220,"next":"/chembl/api/data/molecule.json?offset=150"},"molecules":[{"molecule_chembl_id":"CHEMBL300","pref_name":"PAGE3","max_phase":"1.0","molecule_structures":{"standard_inchi_key":"BSYNCCCCCCCCCC-UHFFFAOYSA-N"}}]}"#.to_owned())
            } else if url.as_str().contains("offset=50") {
                Ok(r#"{"page_meta":{"limit":50,"offset":50,"total_count":220,"next":"/chembl/api/data/molecule.json?offset=100"},"molecules":[{"molecule_chembl_id":"CHEMBL25","pref_name":"ASPIRIN","max_phase":"4.0","molecule_structures":{"standard_inchi_key":"BSYNRYMUTXBXSQ-UHFFFAOYSA-N"}}]}"#.to_owned())
            } else if url.as_str().contains("istartswith=BSYN") && url.as_str().contains("limit=50") {
                Ok(r#"{"page_meta":{"limit":50,"offset":0,"total_count":220,"next":"/chembl/api/data/molecule.json?offset=50"},"molecules":[{"molecule_chembl_id":"CHEMBL100","pref_name":"PAGE1","max_phase":"0.0","molecule_structures":{"standard_inchi_key":"BSYNAAAAAAAAAA-UHFFFAOYSA-N"}}]}"#.to_owned())
            } else {
                Ok(r#"{"molecules":[{"molecule_chembl_id":"CHEMBL25","pref_name":"ASPIRIN","max_phase":"4.0","molecule_structures":{"standard_inchi_key":"BSYNRYMUTXBXSQ-UHFFFAOYSA-N"}}]}"#.to_owned())
            }
        } else {
            Ok(r#"{"results":[{"doi":"https://doi.org/10.1021/cr00039a007","title":"Cross Coupling","publication_year":1995,"primary_location":{"source":{"display_name":"Chem. Rev."}}}]}"#.to_owned())
        }
    }

    fn fetch_https_form_json(&self, url: &url::Url, form_body: &str) -> Result<String, LookupError> {
        self.requests.lock().unwrap().push((
            url.as_str().to_owned(),
            Some(form_body.to_owned()),
            true,
        ));
        Ok(r#"{"PropertyTable":{"Properties":[{"CID":702,"MolecularFormula":"C2H6O","MolecularWeight":"46.07","ConnectivitySMILES":"CCO","InChIKey":"LFQSCWFLJHTTHZ-UHFFFAOYSA-N","IUPACName":"ethanol","Title":"Ethanol"}]}}"#.to_owned())
    }
}

#[test]
fn bh4_p0_2_k_anon_reaction_blocks_free_text_and_smiles_tokens() {
    use bondsmith_lookup::{FederatedQueryMode, enrich_reactions_with_federated};

    let shards = open_in_memory_seed_pack(LookupPrivacyMode::KAnonymityAndBlurred).unwrap();
    let gw = FederatedGateway::hybrid_opt_in(
        Box::new(RecordingFederatedTransport::default()),
        EgressLruCache::open_in_memory(32, 600).unwrap(),
        HostRateLimiter::new(50, Duration::from_secs(1)),
        None,
    );

    // 1. Arbitrary free-text proprietary project name MUST NOT be transmitted in KAnonymityAndBlurred.
    let q_secret = ReactionLookupQuery {
        transformation_class: Some("BMS-986165 proprietary coupling".to_owned()),
        ..Default::default()
    };
    let mut resp_secret = lookup_reaction_precedents(&shards, &q_secret).unwrap();
    enrich_reactions_with_federated(
        &gw,
        FederatedQueryMode::KAnonymityAndBlurred,
        &q_secret,
        &mut resp_secret,
    );
    let audit = resp_secret.federated_audit.as_ref().unwrap();
    assert!(!audit.live_queried, "proprietary free-text must not be sent online");
    assert!(audit.sources_queried.is_empty());

    // 2. SMILES syntax chars (`>`, `[`, `]`, `=`, `#`, `(`, `)`, `@`, `/`, `\`) MUST be rejected even in OpenAllowlist.
    for bad_cls in ["A>B", "F/C=C/F", "C(C)C", "C[O-]", "C#N", "C@H", "C\\C"] {
        let q_bad = ReactionLookupQuery {
            transformation_class: Some(bad_cls.to_owned()),
            ..Default::default()
        };
        let mut r = lookup_reaction_precedents(&shards, &q_bad).unwrap();
        enrich_reactions_with_federated(
            &gw,
            FederatedQueryMode::FederatedOpenAllowlist,
            &q_bad,
            &mut r,
        );
        assert!(
            !r.federated_audit.as_ref().unwrap().live_queried,
            "SMILES-like transformation_class `{bad_cls}` must be rejected"
        );
    }

    // 3. Canonical transformation class works cleanly in KAnonymityAndBlurred.
    let q_ok = ReactionLookupQuery {
        transformation_class: Some("suzuki_miyaura".to_owned()),
        ..Default::default()
    };
    let mut r_ok = lookup_reaction_precedents(&shards, &q_ok).unwrap();
    enrich_reactions_with_federated(
        &gw,
        FederatedQueryMode::KAnonymityAndBlurred,
        &q_ok,
        &mut r_ok,
    );
    assert!(r_ok.federated_audit.as_ref().unwrap().live_queried);
    assert_eq!(r_ok.privacy_mode_used, LookupPrivacyMode::KAnonymityAndBlurred);
}

#[test]
fn bh4_p0_3_distinct_federated_open_allowlist_mode_and_secure_audit_log() {
    use bondsmith_lookup::{FederatedQueryMode, enrich_compound_with_federated};

    assert_eq!(
        serde_json::to_string(&LookupPrivacyMode::FederatedOpenAllowlist).unwrap(),
        "\"federated_open_allowlist\""
    );
    assert_eq!(
        FederatedQueryMode::FederatedOpenAllowlist.as_lookup_privacy_mode(),
        LookupPrivacyMode::FederatedOpenAllowlist
    );

    let tmp = unique_temp_dir("p0_3_audit");
    let audit_path = tmp.join("egress_audit.jsonl");

    let gw = FederatedGateway::open_allowlist_opt_in(
        Box::new(RecordingFederatedTransport::default()),
        EgressLruCache::open_in_memory(32, 600).unwrap(),
        HostRateLimiter::new(50, Duration::from_secs(1)),
        Some(audit_path.clone()),
    );
    assert_eq!(gw.mode(), LookupPrivacyMode::FederatedOpenAllowlist);

    let shards = open_in_memory_seed_pack(LookupPrivacyMode::StrictOffline).unwrap();
    let q = CompoundLookupQuery {
        name: Some("Aspirin".to_owned()),
        ..Default::default()
    };
    let mut resp_open = lookup_compound_novelty(&shards, &q).unwrap();
    enrich_compound_with_federated(
        &gw,
        FederatedQueryMode::FederatedOpenAllowlist,
        &q,
        &mut resp_open,
    );
    assert_eq!(
        resp_open.privacy_mode_used,
        LookupPrivacyMode::FederatedOpenAllowlist
    );

    let q_kanon = CompoundLookupQuery {
        inchikey: Some("BSYNRYMUTXBXSQ-UHFFFAOYSA-N".to_owned()),
        ..Default::default()
    };
    let mut resp_kanon = lookup_compound_novelty(&shards, &q_kanon).unwrap();
    enrich_compound_with_federated(
        &gw,
        FederatedQueryMode::KAnonymityAndBlurred,
        &q_kanon,
        &mut resp_kanon,
    );
    assert_eq!(
        resp_kanon.privacy_mode_used,
        LookupPrivacyMode::KAnonymityAndBlurred
    );

    let audit_text = std::fs::read_to_string(&audit_path).unwrap();
    assert!(audit_text.contains("\"privacy_mode\":\"federated_open_allowlist\""));
    assert!(audit_text.contains("\"privacy_mode\":\"k_anonymity_and_blurred\""));

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let mode = std::fs::metadata(&audit_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "egress_audit.jsonl must be 0o600 on Unix");

        let real_target = tmp.join("victim.txt");
        std::fs::write(&real_target, "untouched").unwrap();
        let sym_audit = tmp.join("sym_audit.jsonl");
        symlink(&real_target, &sym_audit).unwrap();
        let sym_gw = FederatedGateway::strict_offline(Some(sym_audit));
        let err = sym_gw
            .execute_federated_json("https://api.openalex.org/works/1", None)
            .unwrap_err();
        assert!(matches!(err, LookupError::Io(_)));
        assert_eq!(std::fs::read_to_string(&real_target).unwrap(), "untouched");
    }

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn bh4_p0_5_malformed_sqlite_inchikey_does_not_panic() {
    let tmp = unique_temp_dir("p0_5_malformed_ik");
    let (paths, _) = materialize_seed_pack(&tmp).unwrap();
    {
        let conn = rusqlite::Connection::open(&paths.surechembl_cc_by_4).unwrap();
        conn.execute(
            "INSERT INTO patent_compounds (
                record_id, inchikey, connectivity_layer, smiles, preferred_name,
                surechembl_id, pubchem_cid, docdb_family_id, patent_id,
                priority_year, patent_family_count, license, attribution_tasl
            ) VALUES (
                'SC-BAD-IK', 'SHORT-é', 'SHORT', 'C', 'BrokenKeyCompound',
                'SCHEMBL999999', NULL, 'FAM-BAD', 'US9999999', 2020, 1, 'CC-BY-4.0', 'SureChEMBL'
            )",
            [],
        )
        .unwrap();
    }
    let mgr = IsolatedShardManager::open_dir(&tmp, LookupPrivacyMode::StrictOffline).unwrap();
    let resp = lookup_compound_novelty(
        &mgr,
        &CompoundLookupQuery {
            name: Some("BrokenKeyCompound".to_owned()),
            ..Default::default()
        },
    )
    .expect("must not panic on malformed SQLite inchikey");
    assert!(
        resp.query_inchikey.is_none(),
        "invalid SQLite inchikey must be discarded"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn bh4_p1_1_include_chembl_share_alike_false_skips_local_and_federated_chembl() {
    use bondsmith_lookup::{FederatedQueryMode, enrich_compound_with_federated};

    // 1. Local: insert a ChEMBL-only compound and ensure include_chembl_share_alike=false skips it.
    let tmp = unique_temp_dir("p1_1_no_chembl");
    let (paths, _) = materialize_seed_pack(&tmp).unwrap();
    {
        let conn = rusqlite::Connection::open(&paths.chembl_cc_by_sa_3).unwrap();
        conn.execute(
            "INSERT INTO chembl_compounds (
                chembl_id, inchikey, connectivity_layer, smiles, preferred_name,
                max_phase, target_count, bioactivity_count, top_target_summary,
                pubchem_cid, license, attribution_tasl
            ) VALUES (
                'CHEMBL999888', 'ZZZZZZZZZZZZZZ-UHFFFAOYSA-N', 'ZZZZZZZZZZZZZZ',
                'CCCCN', 'ChemblOnlyProbeMolecule', 2.0, 1, 5, 'Target X',
                NULL, 'CC-BY-SA-3.0', 'ChEMBL'
            )",
            [],
        )
        .unwrap();
    }
    let mgr = IsolatedShardManager::open_dir(&tmp, LookupPrivacyMode::StrictOffline).unwrap();
    let skipped = lookup_compound_novelty(
        &mgr,
        &CompoundLookupQuery {
            name: Some("ChemblOnlyProbeMolecule".to_owned()),
            include_chembl_share_alike: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(skipped.query_inchikey.is_none());
    assert!(skipped.chembl_summary.is_none());

    let included = lookup_compound_novelty(
        &mgr,
        &CompoundLookupQuery {
            name: Some("ChemblOnlyProbeMolecule".to_owned()),
            include_chembl_share_alike: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        included.query_inchikey.as_deref(),
        Some("ZZZZZZZZZZZZZZ-UHFFFAOYSA-N")
    );
    assert!(included.chembl_summary.is_some());

    // 2. Federated: both KAnonymityAndBlurred and FederatedOpenAllowlist skip EMBL-EBI ChEMBL!
    let gw = FederatedGateway::open_allowlist_opt_in(
        Box::new(RecordingFederatedTransport::default()),
        EgressLruCache::open_in_memory(32, 600).unwrap(),
        HostRateLimiter::new(50, Duration::from_secs(1)),
        None,
    );

    let q_ka = CompoundLookupQuery {
        inchikey: Some("BSYNRYMUTXBXSQ-UHFFFAOYSA-N".to_owned()),
        include_chembl_share_alike: false,
        ..Default::default()
    };
    let mut r_ka = lookup_compound_novelty(&mgr, &q_ka).unwrap();
    enrich_compound_with_federated(&gw, FederatedQueryMode::KAnonymityAndBlurred, &q_ka, &mut r_ka);
    assert!(!r_ka.federated_audit.as_ref().unwrap().live_queried);
    assert!(r_ka.chembl_summary.is_none());

    let q_open = CompoundLookupQuery {
        name: Some("Aspirin".to_owned()),
        include_chembl_share_alike: false,
        ..Default::default()
    };
    let mut r_open = lookup_compound_novelty(&mgr, &q_open).unwrap();
    enrich_compound_with_federated(&gw, FederatedQueryMode::FederatedOpenAllowlist, &q_open, &mut r_open);
    assert!(r_open.chembl_summary.is_none());
    assert!(
        !r_open
            .federated_audit
            .as_ref()
            .unwrap()
            .sources_queried
            .iter()
            .any(|s| s.contains("ChEMBL"))
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn bh4_p1_2_pubchem_ez_smiles_uses_form_post_and_name_fallback() {
    use bondsmith_lookup::{FederatedQueryMode, enrich_compound_with_federated};

    let transport = std::sync::Arc::new(RecordingFederatedTransport::default());
    #[derive(Debug)]
    struct ArcTransport(std::sync::Arc<RecordingFederatedTransport>);
    impl FederatedTransport for ArcTransport {
        fn fetch_https_json(&self, url: &url::Url, body: Option<&str>) -> Result<String, LookupError> {
            self.0.fetch_https_json(url, body)
        }
        fn fetch_https_form_json(&self, url: &url::Url, body: &str) -> Result<String, LookupError> {
            self.0.fetch_https_form_json(url, body)
        }
    }

    let gw = FederatedGateway::open_allowlist_opt_in(
        Box::new(ArcTransport(transport.clone())),
        EgressLruCache::open_in_memory(32, 600).unwrap(),
        HostRateLimiter::new(50, Duration::from_secs(1)),
        None,
    );
    let shards = open_in_memory_seed_pack(LookupPrivacyMode::StrictOffline).unwrap();

    // 1. E/Z SMILES passed in `query.name` -> detected as SMILES and sent via POST form body.
    let q_ez = CompoundLookupQuery {
        name: Some("F/C=C/F".to_owned()),
        include_chembl_share_alike: false,
        ..Default::default()
    };
    let mut r_ez = lookup_compound_novelty(&shards, &q_ez).unwrap();
    enrich_compound_with_federated(&gw, FederatedQueryMode::FederatedOpenAllowlist, &q_ez, &mut r_ez);
    let reqs = transport.snapshot();
    assert!(
        reqs.iter().any(|(u, body, is_form)| {
            *is_form
                && u.contains("/compound/smiles/property/")
                && body.as_deref() == Some("smiles=F%2FC%3DC%2FF")
        }),
        "E/Z SMILES must use PubChem form POST: {reqs:?}"
    );

    // 2. Short SMILES `CCO` in `query.name` -> `/name/CCO` returns 404 -> falls back to POST `/smiles/`.
    let q_cco = CompoundLookupQuery {
        name: Some("CCO".to_owned()),
        include_chembl_share_alike: false,
        ..Default::default()
    };
    let mut r_cco = lookup_compound_novelty(&shards, &q_cco).unwrap();
    enrich_compound_with_federated(&gw, FederatedQueryMode::FederatedOpenAllowlist, &q_cco, &mut r_cco);
    let reqs2 = transport.snapshot();
    assert!(
        reqs2.iter().any(|(u, body, is_form)| {
            *is_form
                && u.contains("/compound/smiles/property/")
                && body.as_deref() == Some("smiles=CCO")
        }),
        "404 on /name/CCO must fall back to PubChem SMILES POST: {reqs2:?}"
    );
    assert_eq!(
        r_cco.query_inchikey.as_deref(),
        Some("LFQSCWFLJHTTHZ-UHFFFAOYSA-N")
    );
}

#[test]
fn bh4_p1_6_like_wildcards_escaped_and_exact_name_preferred() {
    let tmp = unique_temp_dir("p1_6_like_escape");
    let (paths, _) = materialize_seed_pack(&tmp).unwrap();
    {
        let conn = rusqlite::Connection::open(&paths.surechembl_cc_by_4).unwrap();
        // Insert a longer compound containing "probe" BEFORE the exact "probe" row.
        conn.execute(
            "INSERT INTO patent_compounds (
                record_id, inchikey, connectivity_layer, smiles, preferred_name,
                surechembl_id, pubchem_cid, docdb_family_id, patent_id,
                priority_year, patent_family_count, license, attribution_tasl
            ) VALUES (
                'SC-SUBSTR', 'AAAAAAAAAAAAAA-UHFFFAOYSA-N', 'AAAAAAAAAAAAAA', 'CCC', 'MethylProbeEster',
                'SCHEMBL1001', NULL, 'FAM-1', 'US1001', 2015, 1, 'CC-BY-4.0', 'SureChEMBL'
            ), (
                'SC-EXACT', 'BBBBBBBBBBBBBB-UHFFFAOYSA-N', 'BBBBBBBBBBBBBB', 'CC', 'Probe',
                'SCHEMBL1002', NULL, 'FAM-2', 'US1002', 2016, 1, 'CC-BY-4.0', 'SureChEMBL'
            )",
            [],
        )
        .unwrap();
    }
    let mgr = IsolatedShardManager::open_dir(&tmp, LookupPrivacyMode::StrictOffline).unwrap();

    // Wildcard-only query `"%"` and `"_____"` must NOT match arbitrary compounds!
    let wild = lookup_compound_novelty(
        &mgr,
        &CompoundLookupQuery {
            name: Some("%".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(wild.query_inchikey.is_none(), "`%` must be escaped in LIKE");

    let under = lookup_compound_novelty(
        &mgr,
        &CompoundLookupQuery {
            name: Some("_____".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(under.query_inchikey.is_none(), "`_` must be escaped in LIKE");

    // Exact match `"Probe"` must beat substring `"MethylProbeEster"`.
    let exact = lookup_compound_novelty(
        &mgr,
        &CompoundLookupQuery {
            name: Some("Probe".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        exact.query_inchikey.as_deref(),
        Some("BBBBBBBBBBBBBB-UHFFFAOYSA-N")
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn bh4_p1_7_external_links_normalized_and_url_deduplicated() {
    use bondsmith_lookup::{ExternalCompoundLink, FederatedQueryMode, enrich_compound_with_federated};

    let gw = FederatedGateway::open_allowlist_opt_in(
        Box::new(RecordingFederatedTransport::default()),
        EgressLruCache::open_in_memory(32, 600).unwrap(),
        HostRateLimiter::new(50, Duration::from_secs(1)),
        None,
    );
    let shards = open_in_memory_seed_pack(LookupPrivacyMode::StrictOffline).unwrap();
    let q = CompoundLookupQuery {
        name: Some("Aspirin".to_owned()),
        ..Default::default()
    };
    let mut resp = lookup_compound_novelty(&shards, &q).unwrap();
    // Inject a legacy alias pointing to the exact same PubChem URL.
    resp.external_links.push(ExternalCompoundLink {
        id_type: "PubChem".to_owned(),
        identifier: "CID 2244".to_owned(),
        url: "https://pubchem.ncbi.nlm.nih.gov/compound/2244/".to_owned(),
    });
    enrich_compound_with_federated(&gw, FederatedQueryMode::FederatedOpenAllowlist, &q, &mut resp);

    let pubchem_links: Vec<_> = resp
        .external_links
        .iter()
        .filter(|l| l.url.contains("pubchem.ncbi.nlm.nih.gov/compound/2244"))
        .collect();
    assert_eq!(pubchem_links.len(), 1, "duplicate PubChem URL must be deduplicated: {pubchem_links:?}");
    let chembl_links: Vec<_> = resp
        .external_links
        .iter()
        .filter(|l| l.url.contains("CHEMBL25"))
        .collect();
    assert_eq!(chembl_links.len(), 1);
    assert_eq!(chembl_links[0].id_type, "ChEMBL ID");
    assert_eq!(chembl_links[0].identifier, "CHEMBL25");
}

#[test]
fn bh4_p1_8_set_privacy_mode_preserves_attached_byoc_catalog() {
    let mut shards = open_in_memory_seed_pack(LookupPrivacyMode::StrictOffline).unwrap();
    let byoc = ByocCatalog::open_in_memory().unwrap();
    byoc.import_smi_str("inv.smi", "Lab", "CCO\tLAB-1\tLFQSCWFLJHTTHZ-UHFFFAOYSA-N")
        .unwrap();
    shards.attach_byoc(byoc).unwrap();
    assert!(shards.byoc().is_some());

    shards.set_privacy_mode(LookupPrivacyMode::KAnonymityAndBlurred);
    assert_eq!(shards.privacy_mode(), LookupPrivacyMode::KAnonymityAndBlurred);
    assert!(shards.byoc().is_some(), "BYOC catalog must stay attached");

    shards.set_privacy_mode(LookupPrivacyMode::FederatedOpenAllowlist);
    assert_eq!(shards.privacy_mode(), LookupPrivacyMode::FederatedOpenAllowlist);
    assert_eq!(shards.byoc().unwrap().count().unwrap(), 1);
}

#[test]
fn bh4_p2_2_to_p2_5_ord_pressure_byoc_pagination_and_ring_double_bond() {
    use bondsmith_lookup::{FederatedQueryMode, enrich_compound_with_federated};

    // BH4-P2-2: ORD pressure emitted with atmosphere only (no setpoint).
    let bundle = export_verified_ord_deposit(&OrdDepositRequest {
        reaction_id: "ord_atm_only".to_owned(),
        title: "Argon atmosphere test".to_owned(),
        components: vec![
            OrdComponentInput {
                name: "Reactant".to_owned(),
                smiles: "CCO".to_owned(),
                inchikey: None,
                role: OrdComponentRole::Reactant,
                equiv: Some(1.0),
                amount_mmol: None,
                volume_ml: None,
            },
            OrdComponentInput {
                name: "Product".to_owned(),
                smiles: "CC=O".to_owned(),
                inchikey: None,
                role: OrdComponentRole::Product,
                equiv: None,
                amount_mmol: None,
                volume_ml: None,
            },
        ],
        yield_pct: Some(85.0),
        conditions: OrdConditionInput {
            atmosphere: Some("ARGON".to_owned()),
            pressure_atm: None,
            ..Default::default()
        },
        characterization: OrdCharacterizationInput::default(),
        doi_or_preprint: None,
        depositor_license: OrdDepositLicense::Cc0,
        embargo_until_doi: false,
        allow_depositor_email: false,
        depositor_email: None,
        notes: None,
    })
    .unwrap();
    let pressure = &bundle.ord_reaction_json["conditions"]["pressure"];
    assert_eq!(pressure["atmosphere"]["type"].as_str(), Some("ARGON"));
    assert!(pressure.get("setpoint").is_none());

    // BH4-P2-3: BYOC strips CAS across all .smi columns and rejects symlinks.
    let byoc = ByocCatalog::open_in_memory().unwrap();
    let summary = byoc
        .import_smi_str(
            "cas_probe.smi",
            "SupplierA",
            "CCO\t50-78-2\t64-17-5\t7732-18-5\t58-08-2\tin_stock\t12.0",
        )
        .unwrap();
    assert_eq!(summary.records_imported, 1);
    assert_eq!(summary.cas_fields_stripped, 4);
    let hits = byoc.lookup(None, None, Some("CCO")).unwrap();
    assert_eq!(hits.len(), 1);
    assert_ne!(hits[0].catalog_id, "50-78-2");
    assert_ne!(hits[0].supplier, "7732-18-5");
    assert_ne!(hits[0].compound_name, "58-08-2");

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let tmp = unique_temp_dir("p2_3_byoc_sym");
        let real = tmp.join("real.smi");
        std::fs::write(&real, "CCO\tCAT-1\n").unwrap();
        let sym = tmp.join("link.smi");
        symlink(&real, &sym).unwrap();
        assert!(byoc.import_smi_file(&sym, "Lab").is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // BH4-P2-4: ChEMBL k-Anon follows up to 3 pages (finding Aspirin on page 2) and warns on truncation.
    let gw = FederatedGateway::hybrid_opt_in(
        Box::new(RecordingFederatedTransport::default()),
        EgressLruCache::open_in_memory(32, 600).unwrap(),
        HostRateLimiter::new(50, Duration::from_secs(1)),
        None,
    );
    let shards = open_in_memory_seed_pack(LookupPrivacyMode::StrictOffline).unwrap();
    let q_ka = CompoundLookupQuery {
        inchikey: Some("BSYNRYMUTXBXSQ-UHFFFAOYSA-N".to_owned()),
        ..Default::default()
    };
    let mut r_ka = lookup_compound_novelty(&shards, &q_ka).unwrap();
    enrich_compound_with_federated(&gw, FederatedQueryMode::KAnonymityAndBlurred, &q_ka, &mut r_ka);
    assert!(
        r_ka.federated_compounds
            .iter()
            .any(|c| c.identifier == "CHEMBL25"),
        "bounded k-Anon pagination must discover page 2 hit"
    );
    assert!(
        r_ka.federated_audit
            .as_ref()
            .unwrap()
            .notes
            .iter()
            .any(|n| n.contains("truncated") && n.contains("220")),
        "truncation warning must be surfaced in summary.notes: {:?}",
        r_ka.federated_audit
    );

    // BH4-P2-5: Ring closure preserves double-bond symbol `=1` when blurring cyclic alkene.
    let preview = blur_reaction_center("C=1CCCCC1", "C1CCCCC1", 2).unwrap();
    let reactant_blur = preview.blurred_reaction_smiles.split(">>").next().unwrap();
    assert!(
        reactant_blur.contains('='),
        "double bond ring closure must be preserved in blurred SMILES: {reactant_blur}"
    );
}

#[test]
fn bh7_p0_2_openalex_rejects_javascript_external_url() {
    let tmp = unique_temp_dir("bh7_p0_2_xss_url");
    let (paths, _) = materialize_seed_pack(&tmp).unwrap();
    {
        let conn = rusqlite::Connection::open(&paths.openalex_cc0_meta).unwrap();
        conn.execute(
            "INSERT INTO metadata_pointers (
                doi, title, journal, year, transformation_class, source_kind, badge, external_url, license
            ) VALUES (
                '10.9999/xss.probe', 'Malicious Pointer', 'Bad Journal', 2025,
                'suzuki_miyaura', 'openalex_meta', 'OpenAlex', 'javascript:alert(1)', 'CC0-1.0'
            )",
            [],
        )
        .unwrap();
    }
    let mgr = IsolatedShardManager::open_dir(&tmp, LookupPrivacyMode::StrictOffline).unwrap();
    let resp = lookup_reaction_precedents(
        &mgr,
        &ReactionLookupQuery {
            transformation_class: Some("suzuki_miyaura".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let bad = resp
        .secondary_literature_strip
        .iter()
        .find(|p| p.doi == "10.9999/xss.probe")
        .expect("injected row present");
    assert!(
        bad.external_url.is_empty(),
        "non-http(s) external_url must be sanitized to empty string, got {:?}",
        bad.external_url
    );
    assert!(
        resp.secondary_literature_strip
            .iter()
            .filter(|p| p.doi != "10.9999/xss.probe")
            .all(|p| p.external_url.starts_with("https://") || p.external_url.starts_with("http://"))
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::LookupError;
use crate::license_firewall::looks_like_cas_rn;
use crate::privacy::sha256_hex;

/// Permitted open licenses for verified SI-to-ORD public deposits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrdDepositLicense {
    CcBySa4,
    Cc0,
}

impl OrdDepositLicense {
    pub fn as_spdx(self) -> &'static str {
        match self {
            Self::CcBySa4 => "CC-BY-SA-4.0",
            Self::Cc0 => "CC0-1.0",
        }
    }
}

/// Reaction component role mapped cleanly to ORD Reaction schema v0.3 `ReactionRole`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrdComponentRole {
    Reactant,
    Reagent,
    Solvent,
    Catalyst,
    Ligand,
    Base,
    Product,
    InternalStandard,
}

impl OrdComponentRole {
    fn to_ord_v03_role(self) -> &'static str {
        match self {
            Self::Reactant => "REACTANT",
            Self::Reagent => "REAGENT",
            Self::Solvent => "SOLVENT",
            Self::Catalyst | Self::Ligand => "CATALYST",
            Self::Base => "REAGENT",
            Self::Product => "PRODUCT",
            Self::InternalStandard => "INTERNAL_STANDARD",
        }
    }
}

/// Chemical component input for [`OrdDepositRequest`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrdComponentInput {
    pub name: String,
    pub smiles: String,
    pub inchikey: Option<String>,
    pub role: OrdComponentRole,
    pub equiv: Option<f64>,
    pub amount_mmol: Option<f64>,
    pub volume_ml: Option<f64>,
}

/// Reaction conditions for [`OrdDepositRequest`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OrdConditionInput {
    pub temperature_c: Option<f64>,
    pub time_hours: Option<f64>,
    pub atmosphere: Option<String>,
    pub stirring_rpm: Option<u32>,
    pub pressure_atm: Option<f64>,
}

/// Analytical characterization provenance (NMReData + HRMS) linked to the ORD deposit.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OrdCharacterizationInput {
    pub nmredata_sha256: Option<String>,
    #[serde(default)]
    pub nmr_nuclei: Vec<String>,
    pub nmr_solvent: Option<String>,
    #[serde(default)]
    pub hrms_verified: bool,
    pub hrms_formula: Option<String>,
    pub hrms_calc_mz: Option<f64>,
    pub hrms_found_mz: Option<f64>,
}

/// Request payload for [`export_verified_ord_deposit`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrdDepositRequest {
    pub reaction_id: String,
    pub title: String,
    pub components: Vec<OrdComponentInput>,
    pub yield_pct: Option<f64>,
    #[serde(default)]
    pub conditions: OrdConditionInput,
    #[serde(default)]
    pub characterization: OrdCharacterizationInput,
    pub doi_or_preprint: Option<String>,
    pub depositor_license: OrdDepositLicense,
    /// When `true`, blocks public upload until `doi_or_preprint` is populated.
    pub embargo_until_doi: bool,
    /// Explicit opt-in required to retain `depositor_email` in ORD provenance.
    #[serde(default)]
    pub allow_depositor_email: bool,
    pub depositor_email: Option<String>,
    pub notes: Option<String>,
}

/// Verified SI-to-ORD deposit bundle containing ORD Reaction v0.3 JSON, NMReData manifest,
/// PII redaction log, embargo status, and deterministic SHA-256 checksums.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrdDepositBundle {
    pub schema_version: String,
    pub reaction_id: String,
    pub depositor_license: OrdDepositLicense,
    pub embargo_until_doi: bool,
    pub ready_for_public_submission: bool,
    pub ord_reaction_json: Value,
    pub nmredata_manifest_json: Value,
    pub pii_redactions_applied: Vec<String>,
    pub ord_json_sha256: String,
    pub manifest_sha256: String,
    pub bundle_sha256: String,
}

/// Validates standard DOI syntax (`10.\d{4,9}/\S+` or `https://doi.org/10.\d{4,9}/\S+`).
fn is_valid_doi(raw: &str) -> bool {
    let trimmed = raw.trim();
    let body = trimmed.strip_prefix("https://doi.org/").unwrap_or(trimmed);
    let Some(rest) = body.strip_prefix("10.") else {
        return false;
    };
    let Some((registrant, suffix)) = rest.split_once('/') else {
        return false;
    };
    (4..=9).contains(&registrant.len())
        && registrant.bytes().all(|b| b.is_ascii_digit())
        && !suffix.is_empty()
        && !suffix.chars().any(char::is_whitespace)
}

fn is_path_start_at(bytes: &[u8], i: usize) -> bool {
    if i > 0 {
        let prev = bytes[i - 1];
        let boundary = prev.is_ascii_whitespace()
            || matches!(
                prev,
                b'(' | b'[' | b'{' | b'"' | b'\'' | b';' | b',' | b'=' | b'<'
            )
            || (prev == b':' && !(i >= 3 && bytes[i - 3..i] == *b"://"));
        if !boundary {
            return false;
        }
    }

    let rest = &bytes[i..];
    const PREFIXES: &[&[u8]] = &[
        b"file://",
        b"/users/",
        b"/home/",
        b"/data/",
        b"/gpfs/",
        b"/scratch/",
        b"/var/",
        b"/tmp/",
        b"/volumes/",
        b"/mnt/",
        b"~/",
    ];
    for pref in PREFIXES {
        if rest.len() >= pref.len() && rest[..pref.len()].eq_ignore_ascii_case(pref) {
            return true;
        }
    }
    // Windows drive letter paths: `C:\...` or `D:/...`
    rest.len() >= 3
        && rest[0].is_ascii_alphabetic()
        && rest[1] == b':'
        && (rest[2] == b'\\' || rest[2] == b'/')
}

fn token_contains_cas_rn(stripped: &str) -> bool {
    if looks_like_cas_rn(stripped) {
        return true;
    }
    // Catch prefixed forms like `CAS:50-78-2`, `CAS#50-78-2`, `cas_rn=50-78-2`, `CAS-50-78-2`
    let lower = stripped.to_ascii_lowercase();
    for sep in [':', '=', '#'] {
        if let Some((_, rhs)) = stripped.rsplit_once(sep) {
            let cand = rhs.trim_matches(|c: char| {
                matches!(
                    c,
                    ',' | '.' | ';' | ':' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\'' | '!' | '?'
                )
            });
            if looks_like_cas_rn(cand) {
                return true;
            }
        }
    }
    if let Some(rest) = lower.strip_prefix("cas-")
        && looks_like_cas_rn(rest)
    {
        return true;
    }
    false
}

/// Scrubs accidental absolute local filesystem paths (including paths with spaces), emails
/// (unless opted-in), and raw CAS RNs (including prefixed or punctuated forms) from free-text
/// fields before public ORD serialization.
fn scrub_text_field(
    field_name: &str,
    input: &str,
    allow_email: bool,
    redactions: &mut Vec<String>,
) -> String {
    // Pass 1: Redact local paths, including paths containing spaces up to newline/semicolon/paren/quote/end
    // (or the start of a subsequent local path).
    let bytes = input.as_bytes();
    let mut after_paths = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if is_path_start_at(bytes, i) {
            let mut j = i + 1;
            while j < bytes.len() {
                let b = bytes[j];
                if matches!(b, b'\n' | b'\r' | b';' | b'(' | b')' | b'"' | b'\'') {
                    break;
                }
                if j > i + 2 && is_path_start_at(bytes, j) {
                    break;
                }
                j += 1;
            }
            // Trim trailing spaces so punctuation/next path stays cleanly separated.
            let mut end = j;
            while end > i && bytes[end - 1].is_ascii_whitespace() {
                end -= 1;
            }
            redactions.push(format!("{field_name}:redacted_local_path"));
            after_paths.push_str("[REDACTED_PATH]");
            i = end;
        } else {
            let ch = input[i..].chars().next().unwrap_or('\0');
            after_paths.push(ch);
            i += ch.len_utf8();
        }
    }

    // Pass 2: Redact unapproved emails and CAS RNs (including prefixed/punctuated tokens).
    let mut tokens: Vec<String> = Vec::new();
    for raw_tok in after_paths.split_whitespace() {
        let stripped = raw_tok.trim_matches(|c: char| {
            matches!(
                c,
                ',' | '.' | ';' | ':' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '"' | '\'' | '!' | '?'
            )
        });
        let email_candidate = stripped
            .strip_prefix("mailto:")
            .or_else(|| stripped.strip_prefix("MAILTO:"))
            .unwrap_or(stripped);

        let is_email = !allow_email
            && email_candidate.contains('@')
            && email_candidate.split('@').count() == 2
            && email_candidate
                .split('@')
                .nth(1)
                .is_some_and(|dom| dom.contains('.') && !dom.starts_with('.') && !dom.ends_with('.'));

        let is_cas = token_contains_cas_rn(stripped);

        if is_email {
            redactions.push(format!("{field_name}:redacted_email"));
            tokens.push("[REDACTED_EMAIL]".to_string());
        } else if is_cas {
            redactions.push(format!("{field_name}:redacted_cas_rn"));
            tokens.push("[REDACTED_ID]".to_string());
        } else {
            tokens.push(raw_tok.to_string());
        }
    }
    tokens.join(" ")
}

/// Converts a verified BondSmith reaction & characterization record into a schema-structured
/// **ORD Reaction v0.3 JSON** bundle + `NMReData` link manifest, enforcing `embargo_until_doi`,
/// scrubbing local file paths / unapproved PII, validating depositor license (`CC BY-SA 4.0` or `CC0`),
/// and attaching SHA-256 checksums.
pub fn export_verified_ord_deposit(req: &OrdDepositRequest) -> Result<OrdDepositBundle, LookupError> {
    if req.reaction_id.trim().is_empty() {
        return Err(LookupError::InvalidExportRequest {
            reason: "reaction_id must not be empty".to_string(),
        });
    }
    if req.title.trim().is_empty() {
        return Err(LookupError::InvalidExportRequest {
            reason: "title must not be empty".to_string(),
        });
    }

    let has_reactant = req
        .components
        .iter()
        .any(|c| c.role == OrdComponentRole::Reactant && !c.smiles.trim().is_empty());
    let has_product = req
        .components
        .iter()
        .any(|c| c.role == OrdComponentRole::Product && !c.smiles.trim().is_empty());
    if !has_reactant || !has_product {
        return Err(LookupError::InvalidExportRequest {
            reason: "ORD deposit requires at least one reactant and one product with valid SMILES"
                .to_string(),
        });
    }

    if let Some(y) = req.yield_pct
        && !(0.0..=100.0).contains(&y)
    {
        return Err(LookupError::InvalidExportRequest {
            reason: format!("yield_pct {y} is outside [0.0, 100.0]"),
        });
    }

    if let Some(ref h) = req.characterization.nmredata_sha256 {
        let trimmed = h.trim();
        let valid_sha = trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit());
        if !valid_sha {
            return Err(LookupError::InvalidExportRequest {
                reason: format!("nmredata_sha256 must be a 64-char hex SHA-256 digest, got '{trimmed}'"),
            });
        }
    }

    let mut pii_redactions_applied = Vec::new();
    let clean_reaction_id = scrub_text_field(
        "reaction_id",
        req.reaction_id.trim(),
        false,
        &mut pii_redactions_applied,
    );
    let clean_title = scrub_text_field("title", &req.title, false, &mut pii_redactions_applied);
    let clean_notes = req
        .notes
        .as_deref()
        .map(|n| scrub_text_field("notes", n, false, &mut pii_redactions_applied));

    let clean_email = match (&req.depositor_email, req.allow_depositor_email) {
        (Some(email), true) if !email.trim().is_empty() => Some(email.trim().to_string()),
        (Some(email), false) if !email.trim().is_empty() => {
            pii_redactions_applied.push("depositor_email:stripped_opt_in_required".to_string());
            None
        }
        _ => None,
    };

    let clean_doi = req
        .doi_or_preprint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| scrub_text_field("doi_or_preprint", s, false, &mut pii_redactions_applied));

    let ready_for_public_submission =
        !req.embargo_until_doi || clean_doi.as_deref().is_some_and(is_valid_doi);

    // Build ORD Reaction v0.3 `inputs` and `outcomes`
    let mut inputs_map = serde_json::Map::new();
    let mut products_vec: Vec<Value> = Vec::new();
    let mut reactant_smiles_list: Vec<String> = Vec::new();
    let mut product_smiles_list: Vec<String> = Vec::new();

    for (idx, comp) in req.components.iter().enumerate() {
        let clean_name = scrub_text_field(
            &format!("component[{idx}].name"),
            &comp.name,
            false,
            &mut pii_redactions_applied,
        );

        let trimmed_smiles = comp.smiles.trim();
        let mut identifiers = Vec::new();
        if !trimmed_smiles.is_empty() {
            identifiers.push(json!({
                "type": "SMILES",
                "value": trimmed_smiles,
            }));
        }
        if let Some(ref ik) = comp.inchikey {
            identifiers.push(json!({
                "type": "INCHI_KEY",
                "value": ik.trim().to_ascii_uppercase(),
            }));
        }
        if !clean_name.is_empty() {
            identifiers.push(json!({
                "type": "NAME",
                "value": clean_name,
            }));
        }

        if comp.role == OrdComponentRole::Product {
            if !trimmed_smiles.is_empty() {
                product_smiles_list.push(trimmed_smiles.to_string());
            }
            let mut measurements = Vec::new();
            if let Some(y) = req.yield_pct {
                measurements.push(json!({
                    "type": "YIELD",
                    "percentage": { "value": y }
                }));
            }
            if req.characterization.hrms_verified {
                measurements.push(json!({
                    "type": "IDENTITY",
                    "analysis_key": "bondsmith_hrms",
                    "is_identity": true
                }));
            }
            if req.characterization.nmredata_sha256.is_some() {
                measurements.push(json!({
                    "type": "IDENTITY",
                    "analysis_key": "bondsmith_nmredata",
                    "is_identity": true
                }));
            }
            products_vec.push(json!({
                "identifiers": identifiers,
                "is_desired_product": true,
                "reaction_role": "PRODUCT",
                "measurements": measurements,
            }));
        } else {
            if comp.role == OrdComponentRole::Reactant && !trimmed_smiles.is_empty() {
                reactant_smiles_list.push(trimmed_smiles.to_string());
            }
            let amount = if let Some(mmol) = comp.amount_mmol {
                json!({ "moles": { "value": mmol, "units": "MILLIMOLE" } })
            } else if let Some(vol) = comp.volume_ml {
                json!({ "volume": { "value": vol, "units": "MILLILITER" } })
            } else {
                json!({})
            };
            let key = format!("{}_{}", comp.role.to_ord_v03_role().to_ascii_lowercase(), idx + 1);
            inputs_map.insert(
                key,
                json!({
                    "components": [{
                        "identifiers": identifiers,
                        "reaction_role": comp.role.to_ord_v03_role(),
                        "amount": amount,
                        "equivalents": comp.equiv,
                    }]
                }),
            );
        }
    }

    let rxn_smiles = format!(
        "{}>>{}",
        reactant_smiles_list.join("."),
        product_smiles_list.join(".")
    );

    let mut analyses_map = serde_json::Map::new();
    if let Some(ref nmr_sha) = req.characterization.nmredata_sha256 {
        analyses_map.insert(
            "bondsmith_nmredata".to_string(),
            json!({
                "type": "NMR_1H",
                "details": "Verified NMReData archive linked by SHA-256",
                "data": {
                    "nmredata_sha256": { "string_value": nmr_sha },
                    "nuclei": { "string_value": req.characterization.nmr_nuclei.join(",") },
                    "solvent": { "string_value": req.characterization.nmr_solvent.clone().unwrap_or_default() }
                }
            }),
        );
    }
    if req.characterization.hrms_verified {
        analyses_map.insert(
            "bondsmith_hrms".to_string(),
            json!({
                "type": "HRMS",
                "details": "BondSmith HRMS formula/mass verification passed",
                "data": {
                    "formula": { "string_value": req.characterization.hrms_formula.clone().unwrap_or_default() },
                    "calc_mz": { "float_value": req.characterization.hrms_calc_mz },
                    "found_mz": { "float_value": req.characterization.hrms_found_mz }
                }
            }),
        );
    }

    let pressure_json = if req.conditions.pressure_atm.is_some()
        || req
            .conditions
            .atmosphere
            .as_deref()
            .is_some_and(|a| !a.trim().is_empty())
    {
        let mut p_obj = serde_json::Map::new();
        let atm_type = req
            .conditions
            .atmosphere
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("NITROGEN");
        p_obj.insert("atmosphere".to_string(), json!({ "type": atm_type }));
        if let Some(atm) = req.conditions.pressure_atm {
            p_obj.insert(
                "setpoint".to_string(),
                json!({ "value": atm, "units": "ATMOSPHERE" }),
            );
        }
        Some(Value::Object(p_obj))
    } else {
        None
    };

    let ord_reaction_json = json!({
        "schema_version": "ord-schema-v0.3",
        "reaction_id": clean_reaction_id,
        "identifiers": [
            {
                "type": "REACTION_SMILES",
                "value": rxn_smiles,
                "is_mapped": false
            },
            {
                "type": "NAME",
                "value": clean_title
            }
        ],
        "inputs": Value::Object(inputs_map),
        "conditions": {
            "temperature": req.conditions.temperature_c.map(|c| json!({
                "setpoint": { "value": c, "units": "CELSIUS" }
            })),
            "pressure": pressure_json,
            "stirring": req.conditions.stirring_rpm.map(|rpm| json!({
                "rate": { "rpm": rpm }
            })),
            "conditions_are_dynamic": false
        },
        "notes": {
            "procedure_details": clean_notes.unwrap_or_default()
        },
        "outcomes": [{
            "reaction_time": req.conditions.time_hours.map(|h| json!({
                "value": h,
                "units": "HOUR"
            })),
            "products": products_vec,
            "analyses": Value::Object(analyses_map)
        }],
        "provenance": {
            "doi": clean_doi,
            "license": req.depositor_license.as_spdx(),
            "embargo_until_doi": req.embargo_until_doi,
            "ready_for_public_submission": ready_for_public_submission,
            "record_created": {
                "person": {
                    "email": clean_email,
                    "organization": "BondSmith Open SI-to-ORD Exporter"
                }
            },
            "is_mined": false
        }
    });

    let ord_canonical_str = serde_json::to_string_pretty(&ord_reaction_json)?;
    let ord_json_sha256 = sha256_hex(&ord_canonical_str);

    let nmredata_manifest_json = json!({
        "manifest_version": "1.0",
        "reaction_id": clean_reaction_id,
        "ord_reaction_sha256": ord_json_sha256,
        "license": req.depositor_license.as_spdx(),
        "embargo_until_doi": req.embargo_until_doi,
        "ready_for_public_submission": ready_for_public_submission,
        "doi_or_preprint": clean_doi,
        "nmredata_archive": {
            "sha256": req.characterization.nmredata_sha256,
            "nuclei": req.characterization.nmr_nuclei,
            "solvent": req.characterization.nmr_solvent,
        },
        "hrms_verification": {
            "verified": req.characterization.hrms_verified,
            "formula": req.characterization.hrms_formula,
            "calc_mz": req.characterization.hrms_calc_mz,
            "found_mz": req.characterization.hrms_found_mz,
        }
    });

    let manifest_canonical_str = serde_json::to_string_pretty(&nmredata_manifest_json)?;
    let manifest_sha256 = sha256_hex(&manifest_canonical_str);
    let bundle_sha256 = sha256_hex(&format!("{ord_json_sha256}:{manifest_sha256}"));

    Ok(OrdDepositBundle {
        schema_version: "ord-schema-v0.3".to_string(),
        reaction_id: clean_reaction_id,
        depositor_license: req.depositor_license,
        embargo_until_doi: req.embargo_until_doi,
        ready_for_public_submission,
        ord_reaction_json,
        nmredata_manifest_json,
        pii_redactions_applied,
        ord_json_sha256,
        manifest_sha256,
        bundle_sha256,
    })
}

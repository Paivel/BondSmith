//! Headless `bondsmith` CLI binary (std-only argument parser, zero external CLI dependencies).

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use bondsmith_cli::{
    CliError, VaultIndex, VaultQuery, audit_path, compile_si_from_study_path, diff_paths,
    run_batch,
};
use bondsmith_engine::v04_dto::symlink_safe_atomic_write;
use bondsmith_engine::v13_ops::{
    CompoundLookupRequest, CompoundLookupResponse, NmrRefLookupRequest, OrdDepositRequestDto,
    ReactionLookupRequest, ReactionLookupResponse, lookup_compound_novelty_impl,
    lookup_export_verified_ord_impl, lookup_reaction_precedents_impl, lookup_reference_nmr_impl,
};
use chem_model::to_canonical_json_string;

const USAGE: &str = "\
bondsmith — Headless chemistry, NMR DSP, PhD Vault, open lookup, audit, diff & SI compiler

USAGE:
  bondsmith vault index <dir> --index <path> [--json]
  bondsmith vault search --index <path> [--query <text>] [--notebook <id>]
                         [--nucleus <nuc>] [--formula <formula>] [--solvent <solv>]
                         [--exp2d <type>] [--smiles <smiles>] [--limit <n>] [--json]
  bondsmith batch <dir> [--macro <file>] [--out-json <file>]
  bondsmith audit <study_json_or_chemz> [--json]
  bondsmith diff <study_a> <study_b> [--json]
  bondsmith compile-si <study> --out-pdf <pdf> [--out-docx <docx>] [--out-sty <sty>]
  bondsmith lookup-reactions [--query <class>] [--reaction-smiles <rxn>]
                             [--reactants <smi>] [--products <smi>]
                             [--scale <flask|hte|process>] [--green-only]
                             [--exclude-prophetic] [--max-temp <c>] [--metal <m>]
                             [--blur] [--k-anon|--online|--privacy-mode <m>] [--limit <n>] [--json]
  bondsmith lookup-compound [--smiles <smi>] [--inchikey <ik>] [--query <name>]
                            [--connectivity-only] [--k-anon|--online|--privacy-mode <m>] [--json]
  bondsmith lookup-nmr [--smiles <smi>] [--inchikey <ik>] [--query <name>]
                       [--nucleus <1H|13C>] [--solvent <solv>] [--limit <n>] [--json]
  bondsmith export-ord --title <title> --reaction-smiles <rxn> [--yield <pct>]
                       [--license <cc_by_sa_4|cc0>] [--embargo-until-doi] [--doi <doi>]
                       [--nmredata-sha256 <hex>] [--hrms-verified]
                       [--conditions-json <json>] [--out <file>] [--json]
  bondsmith --help | --version

EXIT CODES:
  0  Success (or audit passed with zero hard blockers)
  1  Invalid arguments, I/O error, or processing failure
  2  Pre-submission audit found one or more hard blockers
";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match dispatch(&args) {
        Ok(code) => ExitCode::from(code),
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::from(1)
        }
    }
}

fn dispatch(args: &[String]) -> Result<u8, String> {
    let Some(cmd) = args.first().map(String::as_str) else {
        print!("{USAGE}");
        return Ok(0);
    };

    match cmd {
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            Ok(0)
        }
        "-V" | "--version" | "version" => {
            println!("bondsmith {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        "vault" => cmd_vault(&args[1..]),
        "batch" => cmd_batch(&args[1..]),
        "audit" => cmd_audit(&args[1..]),
        "diff" => cmd_diff(&args[1..]),
        "compile-si" => cmd_compile_si(&args[1..]),
        "lookup-reactions" => cmd_lookup_reactions(&args[1..]),
        "lookup-compound" => cmd_lookup_compound(&args[1..]),
        "lookup-nmr" => cmd_lookup_nmr(&args[1..]),
        "export-ord" => cmd_export_ord(&args[1..]),
        other => Err(format!(
            "unknown subcommand `{other}` (run `bondsmith --help`)"
        )),
    }
}

fn next_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| format!("missing value for `{flag}`"))
}

fn cmd_vault(args: &[String]) -> Result<u8, String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err("expected `vault index` or `vault search`".to_owned());
    };
    match sub {
        "index" => cmd_vault_index(&args[1..]),
        "search" => cmd_vault_search(&args[1..]),
        other => Err(format!("unknown `vault` subcommand `{other}`")),
    }
}

fn cmd_vault_index(args: &[String]) -> Result<u8, String> {
    let mut dir: Option<PathBuf> = None;
    let mut index_path: Option<PathBuf> = None;
    let mut json_out = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--index" | "-i" => {
                index_path = Some(PathBuf::from(next_val(args, &mut i, "--index")?));
            }
            "--json" => json_out = true,
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option `{flag}` for `vault index`"));
            }
            pos => {
                if dir.is_none() {
                    dir = Some(PathBuf::from(pos));
                } else {
                    return Err(format!("unexpected positional argument `{pos}`"));
                }
            }
        }
        i += 1;
    }

    let dir = dir.ok_or_else(|| "missing `<dir>` for `vault index`".to_owned())?;
    let index_path =
        index_path.ok_or_else(|| "missing required `--index <path>` for `vault index`".to_owned())?;

    let index = VaultIndex::build(&dir).map_err(|e| e.to_string())?;
    index.save_gzip(&index_path).map_err(|e| e.to_string())?;

    if json_out {
        let json = to_canonical_json_string(&index.stats).map_err(|e| e.to_string())?;
        print!("{json}");
    } else {
        println!(
            "Indexed {} entries (structures={}, nmr1d={}, nmr2d={}, headers_read={}, binary_opened={}) in {} ms -> {}",
            index.entries.len(),
            index.stats.structures_indexed,
            index.stats.nmr_1d_indexed,
            index.stats.nmr_2d_indexed,
            index.stats.text_headers_read,
            index.stats.binary_nmr_files_opened,
            index.stats.index_duration_ms,
            index_path.display()
        );
    }
    Ok(0)
}

fn cmd_vault_search(args: &[String]) -> Result<u8, String> {
    let mut index_path: Option<PathBuf> = None;
    let mut query = VaultQuery::default();
    let mut json_out = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--index" | "-i" => {
                index_path = Some(PathBuf::from(next_val(args, &mut i, "--index")?));
            }
            "--query" | "-q" => {
                query.text = Some(next_val(args, &mut i, "--query")?.to_owned());
            }
            "--notebook" => {
                query.notebook_id = Some(next_val(args, &mut i, "--notebook")?.to_owned());
            }
            "--nucleus" => {
                query.nucleus = Some(next_val(args, &mut i, "--nucleus")?.to_owned());
            }
            "--formula" => {
                query.formula = Some(next_val(args, &mut i, "--formula")?.to_owned());
            }
            "--solvent" => {
                query.solvent = Some(next_val(args, &mut i, "--solvent")?.to_owned());
            }
            "--exp2d" => {
                query.experiment_2d = Some(next_val(args, &mut i, "--exp2d")?.to_owned());
            }
            "--smiles" => {
                query.smiles = Some(next_val(args, &mut i, "--smiles")?.to_owned());
            }
            "--limit" => {
                let raw = next_val(args, &mut i, "--limit")?;
                let lim: usize = raw
                    .parse()
                    .map_err(|_| format!("invalid integer for `--limit`: `{raw}`"))?;
                query.limit = Some(lim);
            }
            "--json" => json_out = true,
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option `{flag}` for `vault search`"));
            }
            pos => {
                return Err(format!("unexpected positional argument `{pos}`"));
            }
        }
        i += 1;
    }

    let index_path = index_path
        .ok_or_else(|| "missing required `--index <path>` for `vault search`".to_owned())?;
    let index = VaultIndex::load_gzip(&index_path).map_err(|e| e.to_string())?;
    let res = index.search(&query).map_err(|e| e.to_string())?;

    if json_out {
        let json = to_canonical_json_string(&res).map_err(|e| e.to_string())?;
        print!("{json}");
    } else {
        println!(
            "Found {} match(es) across {} entries in {:.3} ms:",
            res.total_matches,
            res.total_entries_scanned,
            res.elapsed_us as f64 / 1000.0
        );
        for hit in &res.hits {
            let title = hit.title.as_deref().unwrap_or("-");
            let formula = hit.formula.as_deref().unwrap_or("-");
            let nuc = hit.nucleus.as_deref().unwrap_or("-");
            let solv = hit.solvent.as_deref().unwrap_or("-");
            println!(
                "  [{}] {} | title={} | formula={} | nuc={} | solvent={}",
                hit.format, hit.rel_path, title, formula, nuc, solv
            );
        }
    }
    Ok(0)
}

fn cmd_batch(args: &[String]) -> Result<u8, String> {
    let mut dir: Option<PathBuf> = None;
    let mut macro_path: Option<PathBuf> = None;
    let mut out_json: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--macro" | "-m" => {
                macro_path = Some(PathBuf::from(next_val(args, &mut i, "--macro")?));
            }
            "--out-json" | "-o" => {
                out_json = Some(PathBuf::from(next_val(args, &mut i, "--out-json")?));
            }
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option `{flag}` for `batch`"));
            }
            pos => {
                if dir.is_none() {
                    dir = Some(PathBuf::from(pos));
                } else {
                    return Err(format!("unexpected positional argument `{pos}`"));
                }
            }
        }
        i += 1;
    }

    let dir = dir.ok_or_else(|| "missing `<dir>` for `batch`".to_owned())?;
    let summary = run_batch(&dir, macro_path.as_deref(), out_json.as_deref())
        .map_err(|e: CliError| e.to_string())?;
    let json = to_canonical_json_string(&summary).map_err(|e| e.to_string())?;
    print!("{json}");
    if summary.failed_count > 0 {
        Ok(1)
    } else {
        Ok(0)
    }
}

fn cmd_audit(args: &[String]) -> Result<u8, String> {
    let mut input_path: Option<PathBuf> = None;
    let mut json_out = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json_out = true,
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option `{flag}` for `audit`"));
            }
            pos => {
                if input_path.is_none() {
                    input_path = Some(PathBuf::from(pos));
                } else {
                    return Err(format!("unexpected positional argument `{pos}`"));
                }
            }
        }
        i += 1;
    }

    let input_path = input_path
        .ok_or_else(|| "missing `<study_json_or_chemz>` for `audit`".to_owned())?;
    let (report, cli_report) = audit_path(&input_path).map_err(|e| e.to_string())?;

    if json_out {
        let json = to_canonical_json_string(&cli_report).map_err(|e| e.to_string())?;
        print!("{json}");
    } else {
        print!("{}", report.audit_summary_markdown);
    }

    if report.is_submittable { Ok(0) } else { Ok(2) }
}

fn cmd_diff(args: &[String]) -> Result<u8, String> {
    let mut path_a: Option<PathBuf> = None;
    let mut path_b: Option<PathBuf> = None;
    let mut json_out = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json_out = true,
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option `{flag}` for `diff`"));
            }
            pos => {
                if path_a.is_none() {
                    path_a = Some(PathBuf::from(pos));
                } else if path_b.is_none() {
                    path_b = Some(PathBuf::from(pos));
                } else {
                    return Err(format!("unexpected positional argument `{pos}`"));
                }
            }
        }
        i += 1;
    }

    let path_a = path_a.ok_or_else(|| "missing `<study_a>` for `diff`".to_owned())?;
    let path_b = path_b.ok_or_else(|| "missing `<study_b>` for `diff`".to_owned())?;

    let diff = diff_paths(&path_a, &path_b).map_err(|e| e.to_string())?;
    if json_out {
        let json = diff.to_canonical_json().map_err(|e| e.to_string())?;
        print!("{json}");
    } else {
        print!("{}", diff.to_markdown());
    }
    Ok(0)
}

fn cmd_compile_si(args: &[String]) -> Result<u8, String> {
    let mut study_path: Option<PathBuf> = None;
    let mut out_pdf: Option<PathBuf> = None;
    let mut out_docx: Option<PathBuf> = None;
    let mut out_sty: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out-pdf" => {
                out_pdf = Some(PathBuf::from(next_val(args, &mut i, "--out-pdf")?));
            }
            "--out-docx" => {
                out_docx = Some(PathBuf::from(next_val(args, &mut i, "--out-docx")?));
            }
            "--out-sty" => {
                out_sty = Some(PathBuf::from(next_val(args, &mut i, "--out-sty")?));
            }
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option `{flag}` for `compile-si`"));
            }
            pos => {
                if study_path.is_none() {
                    study_path = Some(PathBuf::from(pos));
                } else {
                    return Err(format!("unexpected positional argument `{pos}`"));
                }
            }
        }
        i += 1;
    }

    let study_path = study_path.ok_or_else(|| "missing `<study>` for `compile-si`".to_owned())?;
    let out_pdf =
        out_pdf.ok_or_else(|| "missing required `--out-pdf <pdf>` for `compile-si`".to_owned())?;

    let summary = compile_si_from_study_path(
        &study_path,
        &out_pdf,
        out_docx.as_deref(),
        out_sty.as_deref(),
    )
    .map_err(|e| e.to_string())?;
    let json = to_canonical_json_string(&summary).map_err(|e| e.to_string())?;
    print!("{json}");
    Ok(0)
}

fn cmd_lookup_reactions(args: &[String]) -> Result<u8, String> {
    let mut req = ReactionLookupRequest::default();
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--query" | "-q" => {
                req.transformation_query = Some(next_val(args, &mut i, "--query")?.to_owned());
            }
            "--reaction-smiles" => {
                req.reaction_smiles = Some(next_val(args, &mut i, "--reaction-smiles")?.to_owned());
            }
            "--reactants" => {
                req.reactant_smiles = Some(next_val(args, &mut i, "--reactants")?.to_owned());
            }
            "--products" => {
                req.product_smiles = Some(next_val(args, &mut i, "--products")?.to_owned());
            }
            "--scale" => {
                req.scale_filter = Some(next_val(args, &mut i, "--scale")?.to_owned());
            }
            "--green-only" => req.green_solvent_only = Some(true),
            "--exclude-prophetic" => req.exclude_prophetic = Some(true),
            "--max-temp" => {
                let raw = next_val(args, &mut i, "--max-temp")?;
                let val: f64 = raw
                    .parse()
                    .map_err(|_| format!("invalid float for `--max-temp`: `{raw}`"))?;
                req.max_temp_c = Some(val);
            }
            "--metal" => {
                req.metal_filter = Some(next_val(args, &mut i, "--metal")?.to_owned());
            }
            "--blur" => req.use_blurred_center = Some(true),
            "--k-anon" => req.privacy_mode = Some("k_anonymity_and_blurred".to_owned()),
            "--online" => req.privacy_mode = Some("federated_open_allowlist".to_owned()),
            "--privacy-mode" => {
                req.privacy_mode = Some(next_val(args, &mut i, "--privacy-mode")?.to_owned());
            }
            "--limit" => {
                let raw = next_val(args, &mut i, "--limit")?;
                let lim: usize = raw
                    .parse()
                    .map_err(|_| format!("invalid integer for `--limit`: `{raw}`"))?;
                req.max_results = Some(lim);
            }
            "--json" => json_out = true,
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option `{flag}` for `lookup-reactions`"));
            }
            pos => {
                if req.transformation_query.is_none() {
                    req.transformation_query = Some(pos.to_owned());
                } else {
                    return Err(format!("unexpected positional argument `{pos}`"));
                }
            }
        }
        i += 1;
    }

    let res = lookup_reaction_precedents_impl(&req)?;
    if json_out {
        let json = serde_json::to_string_pretty(&res).map_err(|e| e.to_string())?;
        println!("{json}");
    } else {
        print!("{}", format_reaction_lookup_text(&res));
    }
    Ok(0)
}

fn format_reaction_lookup_text(res: &ReactionLookupResponse) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(
        out,
        "Found {} cluster(s) (flask={}, hte={}, prophetic_quarantine={}, dedup={}/{}):",
        res.clusters.len(),
        res.flask_prep_clusters.len(),
        res.nanomole_hte_clusters.len(),
        res.prophetic_quarantine.len(),
        res.total_after_docdb_dedup,
        res.total_raw_matches,
    );
    for c in &res.clusters {
        let med = c
            .representative_yield_median_pct
            .map(|y| format!("{y:.1}%"))
            .unwrap_or_else(|| "-".to_owned());
        let _ = writeln!(
            out,
            "  [{}] {} | scale={:?} | median_yield={} | green={:?} | families={}",
            c.transformation_class,
            c.condition_label,
            c.scale_class,
            med,
            c.green_solvent_rating,
            c.collapsed_family_count,
        );
    }
    if !res.secondary_literature_strip.is_empty() {
        let _ = writeln!(out, "Literature ({}):", res.secondary_literature_strip.len());
        for lit in &res.secondary_literature_strip {
            let _ = writeln!(
                out,
                "  [{}] {} ({}) — {} [{}]",
                lit.badge, lit.title, lit.year, lit.journal, lit.doi
            );
        }
    }
    if let Some(ref audit) = res.federated_audit
        && (audit.live_queried || !audit.sources_queried.is_empty() || !audit.notes.is_empty())
    {
        let sources = if audit.sources_queried.is_empty() {
            "-".to_owned()
        } else {
            audit.sources_queried.join(",")
        };
        let _ = writeln!(
            out,
            "Federated audit: mode={:?} | live_queried={} | sources=[{}] | live_hits={}",
            audit.effective_mode, audit.live_queried, sources, audit.live_hit_count
        );
        for note in &audit.notes {
            let _ = writeln!(out, "  note: {note}");
        }
    }
    out
}

fn cmd_lookup_compound(args: &[String]) -> Result<u8, String> {
    let mut req = CompoundLookupRequest::default();
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--smiles" => {
                req.smiles = Some(next_val(args, &mut i, "--smiles")?.to_owned());
            }
            "--inchikey" => {
                req.inchikey = Some(next_val(args, &mut i, "--inchikey")?.to_owned());
            }
            "--query" | "-q" => {
                req.query = Some(next_val(args, &mut i, "--query")?.to_owned());
            }
            "--connectivity-only" => req.connectivity_layer_only = Some(true),
            "--exact-only" => req.connectivity_layer_only = Some(false),
            "--k-anon" => req.privacy_mode = Some("k_anonymity_and_blurred".to_owned()),
            "--online" => req.privacy_mode = Some("federated_open_allowlist".to_owned()),
            "--privacy-mode" => {
                req.privacy_mode = Some(next_val(args, &mut i, "--privacy-mode")?.to_owned());
            }
            "--json" => json_out = true,
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option `{flag}` for `lookup-compound`"));
            }
            pos => {
                if req.query.is_none() {
                    req.query = Some(pos.to_owned());
                } else {
                    return Err(format!("unexpected positional argument `{pos}`"));
                }
            }
        }
        i += 1;
    }

    let res = lookup_compound_novelty_impl(&req)?;
    if json_out {
        let json = serde_json::to_string_pretty(&res).map_err(|e| e.to_string())?;
        println!("{json}");
    } else {
        print!("{}", format_compound_lookup_text(&res));
    }
    Ok(0)
}

fn format_compound_lookup_text(res: &CompoundLookupResponse) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(
        out,
        "Novelty: {:?} | InChIKey={} | patent_families={} | earliest_year={:?} | uspto_rxns={}",
        res.novelty_status,
        res.query_inchikey.as_deref().unwrap_or("-"),
        res.patent_family_count,
        res.earliest_priority_year,
        res.uspto_reaction_count,
    );
    if !res.federated_compounds.is_empty() {
        let _ = writeln!(
            out,
            "Federated compounds ({}):",
            res.federated_compounds.len()
        );
        for hit in &res.federated_compounds {
            let _ = writeln!(
                out,
                "  [{}] {} ({}) | formula={} | InChIKey={} | {}",
                hit.source,
                hit.title,
                hit.identifier,
                hit.molecular_formula.as_deref().unwrap_or("-"),
                hit.inchikey.as_deref().unwrap_or("-"),
                hit.url
            );
        }
    }
    if !res.federated_literature.is_empty() {
        let _ = writeln!(
            out,
            "Federated literature ({}):",
            res.federated_literature.len()
        );
        for lit in &res.federated_literature {
            let _ = writeln!(
                out,
                "  [{}] {} ({}) — {} [{}]",
                lit.badge, lit.title, lit.year, lit.journal, lit.doi
            );
        }
    }
    if let Some(ref audit) = res.federated_audit
        && (audit.live_queried || !audit.sources_queried.is_empty() || !audit.notes.is_empty())
    {
        let sources = if audit.sources_queried.is_empty() {
            "-".to_owned()
        } else {
            audit.sources_queried.join(",")
        };
        let _ = writeln!(
            out,
            "Federated audit: mode={:?} | live_queried={} | sources=[{}] | live_hits={}",
            audit.effective_mode, audit.live_queried, sources, audit.live_hit_count
        );
        for note in &audit.notes {
            let _ = writeln!(out, "  note: {note}");
        }
    }
    out
}

fn cmd_lookup_nmr(args: &[String]) -> Result<u8, String> {
    let mut req = NmrRefLookupRequest::default();
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--smiles" => {
                req.smiles = Some(next_val(args, &mut i, "--smiles")?.to_owned());
            }
            "--inchikey" => {
                req.inchikey = Some(next_val(args, &mut i, "--inchikey")?.to_owned());
            }
            "--query" | "-q" => {
                req.query = Some(next_val(args, &mut i, "--query")?.to_owned());
            }
            "--nucleus" => {
                req.nucleus = Some(next_val(args, &mut i, "--nucleus")?.to_owned());
            }
            "--solvent" => {
                req.solvent = Some(next_val(args, &mut i, "--solvent")?.to_owned());
            }
            "--limit" => {
                let raw = next_val(args, &mut i, "--limit")?;
                let lim: usize = raw
                    .parse()
                    .map_err(|_| format!("invalid integer for `--limit`: `{raw}`"))?;
                req.limit = Some(lim);
            }
            "--json" => json_out = true,
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option `{flag}` for `lookup-nmr`"));
            }
            pos => {
                if req.query.is_none() {
                    req.query = Some(pos.to_owned());
                } else {
                    return Err(format!("unexpected positional argument `{pos}`"));
                }
            }
        }
        i += 1;
    }

    let res = lookup_reference_nmr_impl(&req)?;
    if json_out {
        let json = serde_json::to_string_pretty(&res).map_err(|e| e.to_string())?;
        println!("{json}");
    } else {
        println!(
            "Found {} reference NMR overlay(s) from {}:",
            res.overlays.len(),
            res.source_shard
        );
        for o in &res.overlays {
            println!(
                "  [{} {} {} MHz] {} ({}) — {} peak(s)",
                o.nucleus,
                o.solvent,
                o.frequency_mhz,
                o.compound_name,
                o.source_id,
                o.peaks.len()
            );
        }
    }
    Ok(0)
}

fn cmd_export_ord(args: &[String]) -> Result<u8, String> {
    let mut req = OrdDepositRequestDto {
        depositor_license: "cc_by_sa_4".to_owned(),
        ..OrdDepositRequestDto::default()
    };
    let mut out_path: Option<PathBuf> = None;
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--title" => {
                req.title = next_val(args, &mut i, "--title")?.to_owned();
            }
            "--reaction-smiles" => {
                req.reaction_smiles = next_val(args, &mut i, "--reaction-smiles")?.to_owned();
            }
            "--yield" => {
                let raw = next_val(args, &mut i, "--yield")?;
                let y: f64 = raw
                    .parse()
                    .map_err(|_| format!("invalid float for `--yield`: `{raw}`"))?;
                req.yield_pct = Some(y);
            }
            "--license" => {
                req.depositor_license = next_val(args, &mut i, "--license")?.to_owned();
            }
            "--embargo-until-doi" => req.embargo_until_doi = true,
            "--doi" => {
                req.doi_or_preprint = Some(next_val(args, &mut i, "--doi")?.to_owned());
            }
            "--nmredata-sha256" => {
                req.nmredata_sha256 = Some(next_val(args, &mut i, "--nmredata-sha256")?.to_owned());
            }
            "--hrms-verified" => req.hrms_verified = Some(true),
            "--conditions-json" => {
                req.conditions_json = Some(next_val(args, &mut i, "--conditions-json")?.to_owned());
            }
            "--out" | "-o" => {
                out_path = Some(PathBuf::from(next_val(args, &mut i, "--out")?));
            }
            "--json" => json_out = true,
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option `{flag}` for `export-ord`"));
            }
            pos => {
                return Err(format!("unexpected positional argument `{pos}`"));
            }
        }
        i += 1;
    }

    let bundle = lookup_export_verified_ord_impl(&req)?;
    let serialized = serde_json::to_string_pretty(&bundle).map_err(|e| e.to_string())?;
    if let Some(ref p) = out_path {
        symlink_safe_atomic_write(p, serialized.as_bytes())
            .map_err(|e| format!("failed writing ORD bundle to `{}`: {e}", p.display()))?;
    }
    if !json_out
        && let Some(ref p) = out_path
    {
        println!(
            "Exported ORD Reaction v0.3 bundle ({}) -> {} | ready_for_public_submission={} | bundle_sha256={}",
            bundle.reaction_id,
            p.display(),
            bundle.ready_for_public_submission,
            bundle.bundle_sha256
        );
    } else {
        println!("{serialized}");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn cli_v13_lookup_and_ord_subcommands_dispatch_cleanly() {
        assert_eq!(
            dispatch(&s(&["lookup-reactions", "--query", "suzuki", "--json"])).unwrap(),
            0
        );
        assert_eq!(
            dispatch(&s(&["lookup-compound", "--query", "Aspirin", "--json"])).unwrap(),
            0
        );
        assert_eq!(
            dispatch(&s(&["lookup-nmr", "--nucleus", "1H", "--json"])).unwrap(),
            0
        );
        assert_eq!(
            dispatch(&s(&[
                "export-ord",
                "--title",
                "CLI ORD Deposit",
                "--reaction-smiles",
                "COc1ccc(Br)cc1.OB(O)c1ccccc1>>COc1ccc(-c2ccccc2)cc1",
                "--yield",
                "88.0",
                "--license",
                "cc0",
                "--embargo-until-doi",
                "--json"
            ]))
            .unwrap(),
            0
        );
    }

    #[test]
    fn lookup_text_output_renders_federated_hits_literature_and_audit_notes() {
        let mut rxn_res = lookup_reaction_precedents_impl(&ReactionLookupRequest {
            transformation_query: Some("suzuki".to_owned()),
            ..ReactionLookupRequest::default()
        })
        .unwrap();
        if let Some(ref mut audit) = rxn_res.federated_audit {
            audit.notes.push("Zero-egress policy enforced".to_owned());
        } else {
            let mut audit: serde_json::Value = serde_json::json!({
                "requested_mode": "strict_offline",
                "effective_mode": "strict_offline",
                "live_queried": false,
                "sources_queried": ["OpenAlex"],
                "live_hit_count": 0,
                "k_anon_prefix_sent": null,
                "notes": ["Zero-egress policy enforced"]
            });
            rxn_res.federated_audit = serde_json::from_value(audit.take()).ok();
        }
        let rxn_text = format_reaction_lookup_text(&rxn_res);
        assert!(rxn_text.contains("Federated audit:"));
        assert!(rxn_text.contains("Zero-egress policy enforced"));

        let mut cmpd_res = lookup_compound_novelty_impl(&CompoundLookupRequest {
            query: Some("Aspirin".to_owned()),
            ..CompoundLookupRequest::default()
        })
        .unwrap();
        cmpd_res.federated_compounds.push(
            serde_json::from_value(serde_json::json!({
                "source": "PubChem",
                "identifier": "CID2244",
                "title": "Aspirin",
                "iupac_name": "2-acetoxybenzoic acid",
                "molecular_formula": "C9H8O4",
                "molecular_weight": "180.16",
                "canonical_smiles": "CC(=O)Oc1ccccc1C(=O)O",
                "inchikey": "BSYNRYMUTXBXSQ-UHFFFAOYSA-N",
                "max_phase": 4.0,
                "license_badge": "Public Domain",
                "url": "https://pubchem.ncbi.nlm.nih.gov/compound/2244"
            }))
            .unwrap(),
        );
        cmpd_res.federated_literature.push(
            serde_json::from_value(serde_json::json!({
                "doi": "10.1021/example.0001",
                "title": "Benchmark Aspirin Synthesis",
                "journal": "J. Org. Chem.",
                "year": 2024,
                "transformation_class": "acylation",
                "source_kind": "journal",
                "badge": "OpenAlex",
                "external_url": "https://doi.org/10.1021/example.0001",
                "license": "cc0"
            }))
            .unwrap(),
        );
        cmpd_res.federated_audit = Some(
            serde_json::from_value(serde_json::json!({
                "requested_mode": "k_anonymity_and_blurred",
                "effective_mode": "k_anonymity_and_blurred",
                "live_queried": true,
                "sources_queried": ["PubChem", "OpenAlex"],
                "live_hit_count": 2,
                "k_anon_prefix_sent": "BSYNRY",
                "notes": ["Sent 6-char k-anon prefix only"]
            }))
            .unwrap(),
        );
        let cmpd_text = format_compound_lookup_text(&cmpd_res);
        assert!(cmpd_text.contains("Federated compounds (1):"));
        assert!(cmpd_text.contains("[PubChem] Aspirin (CID2244)"));
        assert!(cmpd_text.contains("Federated literature (1):"));
        assert!(cmpd_text.contains("Benchmark Aspirin Synthesis"));
        assert!(cmpd_text.contains("Federated audit:"));
        assert!(cmpd_text.contains("Sent 6-char k-anon prefix only"));
    }

    #[cfg(unix)]
    #[test]
    fn export_ord_rejects_symlink_output_path() {
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!(
            "bondsmith-cli-ord-symlink-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target.json");
        std::fs::write(&target, b"keep-me").unwrap();
        let link = dir.join("link.json");
        symlink(&target, &link).unwrap();

        let err = dispatch(&s(&[
            "export-ord",
            "--title",
            "Symlink Test",
            "--reaction-smiles",
            "CC(=O)Cl.OCC>>CC(=O)OCC",
            "--out",
            link.to_str().unwrap(),
        ]))
        .unwrap_err();
        assert!(
            err.to_lowercase().contains("symlink"),
            "expected symlink rejection, got: {err}"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"keep-me");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bh5_p1_7_cmd_batch_returns_exit_1_when_any_experiment_fails() {
        let dir = std::env::temp_dir().join(format!(
            "bondsmith-cli-bh5-p1-7-batch-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let bad_exp = dir.join("corrupt_1d");
        std::fs::create_dir_all(&bad_exp).unwrap();
        // Minimal Bruker acqus marker with empty/truncated fid triggers a processing failure.
        std::fs::write(
            bad_exp.join("acqus"),
            "##TITLE= Corrupt 1D\n##$TD= 1024\n##$SW_h= 5000.0\n##$SFO1= 500.13\n##$BYTORDA= 0\n##$DTYPA= 0\n##END=\n",
        )
        .unwrap();
        std::fs::write(bad_exp.join("fid"), b"").unwrap();
        let out_json = dir.join("batch_summary.json");

        let code = dispatch(&s(&[
            "batch",
            dir.to_str().unwrap(),
            "--out-json",
            out_json.to_str().unwrap(),
        ]))
        .expect("cmd_batch must write summary and return exit code 1");
        assert_eq!(code, 1, "cmd_batch must exit 1 when failed_count > 0");
        let summary: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&out_json).unwrap()).unwrap();
        assert!(
            summary["failed_count"].as_u64().unwrap_or(0) >= 1,
            "expected failed_count >= 1 in batch JSON: {summary}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

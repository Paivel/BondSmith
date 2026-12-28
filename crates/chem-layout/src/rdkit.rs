//! Converts `chem_rdkit_bridge::Molecule2D` (CoordGen 2D coordinates) into a scaled
//! canonical `chem_model::SceneGraph` matching the target journal style's `fixed_bond_length_pt`.

use chem_model::{
    AtomId, BondId, BondOrder, BondStereo, DoubleBondOffset, JournalStyle, Point2D, SceneAtom,
    SceneBond, SceneGraph,
};
use chem_rdkit_bridge::{BondKind, Molecule2D, WedgeKind};

/// Builds a [`SceneGraph`] from an RDKit/CoordGen [`Molecule2D`], scaling coordinates uniformly
/// so the median bond length matches `style.geometry.fixed_bond_length_pt` (e.g., `14.4 pt` for
/// ACS Journal Style, median error `< 1e-6 pt`).
#[must_use]
pub fn scene_from_molecule_2d(mol: &Molecule2D, style: &JournalStyle) -> SceneGraph {
    let target_len = style.geometry.fixed_bond_length_pt;
    let scale = compute_bond_scale(mol, target_len);

    let mut graph = SceneGraph::new(&style.id);

    for atom in &mol.atoms {
        let mut sa = SceneAtom::new(
            AtomId(u64::from(atom.idx) + 1),
            atom.symbol.clone(),
            atom.x * scale,
            atom.y * scale,
        );
        sa.isotope = (atom.isotope > 0).then_some(atom.isotope);
        sa.formal_charge = atom.formal_charge.clamp(i32::from(i8::MIN), i32::from(i8::MAX)) as i8;
        sa.implicit_h = atom.num_hs.min(u32::from(u8::MAX)) as u8;
        sa.radical_electrons = atom.num_radical_electrons.min(u32::from(u8::MAX)) as u8;
        sa.cip = atom.cip.as_ref().map(|c| String::from(c.clone()));
        graph.atoms.push(sa);
    }

    for bond in &mol.bonds {
        let order = match bond.kind {
            BondKind::Single | BondKind::Dative | BondKind::Zero | BondKind::Hydrogen | BondKind::Other => {
                BondOrder::Single
            }
            BondKind::Double => BondOrder::Double,
            BondKind::Triple => BondOrder::Triple,
            BondKind::Quadruple => BondOrder::Quadruple,
            BondKind::Aromatic => BondOrder::Aromatic,
        };
        let stereo = if bond.crossed
            || (bond.kind == BondKind::Double
                && bond.stereo == chem_rdkit_bridge::BondStereo::Any)
        {
            BondStereo::Wavy
        } else {
            match bond.wedge {
                WedgeKind::None => BondStereo::None,
                WedgeKind::Wedge => BondStereo::SolidWedge,
                WedgeKind::Hash => BondStereo::HashedWedge,
                WedgeKind::Wavy => BondStereo::Wavy,
            }
        };
        let mut sb = SceneBond::new(
            BondId(u64::from(bond.idx) + 1),
            AtomId(u64::from(bond.begin) + 1),
            AtomId(u64::from(bond.end) + 1),
            order,
        );
        sb.stereo = stereo;
        sb.double_bond_offset = DoubleBondOffset::Auto;
        sb.cip = bond.cip.as_ref().map(|c| String::from(c.clone()));
        graph.bonds.push(sb);
    }

    // Center coordinates gently around origin while preserving exact relative distances.
    if let Some((min, max)) = graph.bounding_box() {
        let cx = (min.x + max.x) * 0.5;
        let cy = (min.y + max.y) * 0.5;
        for a in &mut graph.atoms {
            a.position = Point2D::new(a.position.x - cx, a.position.y - cy);
        }
    }

    graph
}

/// Computes the median Euclidean bond length (in `pt`) of a [`SceneGraph`].
#[must_use]
pub fn median_bond_length_pt(graph: &SceneGraph) -> Option<f64> {
    let mut lengths = Vec::new();
    for b in &graph.bonds {
        if let (Some(a0), Some(a1)) = (graph.atom(b.begin), graph.atom(b.end)) {
            let d = (a1.position.x - a0.position.x).hypot(a1.position.y - a0.position.y);
            if d > 1e-6 {
                lengths.push(d);
            }
        }
    }
    if lengths.is_empty() {
        return None;
    }
    lengths.sort_by(|a, b| a.total_cmp(b));
    let mid = lengths.len() / 2;
    if lengths.len().is_multiple_of(2) {
        Some((lengths[mid - 1] + lengths[mid]) * 0.5)
    } else {
        Some(lengths[mid])
    }
}

fn compute_bond_scale(mol: &Molecule2D, target_len: f64) -> f64 {
    let mut lengths = Vec::new();
    for b in &mol.bonds {
        if let (Some(a0), Some(a1)) = (
            mol.atoms.get(b.begin as usize),
            mol.atoms.get(b.end as usize),
        ) {
            let d = (a1.x - a0.x).hypot(a1.y - a0.y);
            if d > 1e-6 {
                lengths.push(d);
            }
        }
    }
    if lengths.is_empty() {
        return target_len;
    }
    lengths.sort_by(|a, b| a.total_cmp(b));
    let mid = lengths.len() / 2;
    let median = if lengths.len().is_multiple_of(2) {
        (lengths[mid - 1] + lengths[mid]) * 0.5
    } else {
        lengths[mid]
    };
    if median > 1e-6 {
        target_len / median
    } else {
        target_len
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use chem_model::load_styles_dir;
    use chem_rdkit_bridge::{Atom2D, Bond2D, ChiralTag, Layout};

    fn acs_style() -> JournalStyle {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let styles = load_styles_dir(&root.join("config/styles")).expect("load styles");
        styles["acs_journal_14_4pt"].clone()
    }

    fn dummy_mol_with_bond(
        kind: BondKind,
        crossed: bool,
        stereo: chem_rdkit_bridge::BondStereo,
        wedge: WedgeKind,
    ) -> Molecule2D {
        Molecule2D {
            abi: 1,
            layout: Layout::Coordgen,
            canonical_smiles: "CC=CC".to_owned(),
            inchi: None,
            inchikey: None,
            inchi_return_code: 0,
            inchi_message: None,
            rdkit_formula: "C2H4".to_owned(),
            rdkit_avg_mw: 28.05,
            rdkit_exact_mw: 28.0313,
            net_charge: 0,
            num_fragments: 1,
            stereo: Vec::new(),
            atoms: vec![
                Atom2D {
                    idx: 0,
                    symbol: "C".to_owned(),
                    atomic_num: 6,
                    isotope: 0,
                    formal_charge: 0,
                    num_hs: 1,
                    num_radical_electrons: 0,
                    aromatic: false,
                    x: 0.0,
                    y: 0.0,
                    cip: None,
                    chiral_tag: ChiralTag::None,
                },
                Atom2D {
                    idx: 1,
                    symbol: "C".to_owned(),
                    atomic_num: 6,
                    isotope: 0,
                    formal_charge: 0,
                    num_hs: 1,
                    num_radical_electrons: 0,
                    aromatic: false,
                    x: 1.0,
                    y: 0.0,
                    cip: None,
                    chiral_tag: ChiralTag::None,
                },
            ],
            bonds: vec![Bond2D {
                idx: 0,
                begin: 0,
                end: 1,
                kind,
                aromatic: false,
                wedge,
                cip: None,
                stereo,
                crossed,
            }],
            molblock_v3000: String::new(),
        }
    }

    #[test]
    fn scene_from_molecule_2d_maps_crossed_and_stereo_any_double_bonds_to_wavy() {
        let style = acs_style();

        // 1. `bond.crossed == true` maps to `BondStereo::Wavy` even when `wedge == None`.
        let mol_crossed = dummy_mol_with_bond(
            BondKind::Double,
            true,
            chem_rdkit_bridge::BondStereo::None,
            WedgeKind::None,
        );
        let scene_crossed = scene_from_molecule_2d(&mol_crossed, &style);
        assert_eq!(scene_crossed.bonds[0].order, BondOrder::Double);
        assert_eq!(scene_crossed.bonds[0].stereo, BondStereo::Wavy);

        // 2. Double bond with `BondStereo::Any` maps to `BondStereo::Wavy`.
        let mol_any = dummy_mol_with_bond(
            BondKind::Double,
            false,
            chem_rdkit_bridge::BondStereo::Any,
            WedgeKind::None,
        );
        let scene_any = scene_from_molecule_2d(&mol_any, &style);
        assert_eq!(scene_any.bonds[0].order, BondOrder::Double);
        assert_eq!(scene_any.bonds[0].stereo, BondStereo::Wavy);

        // 3. Regular single bond with `BondStereo::Any` and `crossed == false` still uses `wedge`.
        let mol_single = dummy_mol_with_bond(
            BondKind::Single,
            false,
            chem_rdkit_bridge::BondStereo::Any,
            WedgeKind::Wedge,
        );
        let scene_single = scene_from_molecule_2d(&mol_single, &style);
        assert_eq!(scene_single.bonds[0].stereo, BondStereo::SolidWedge);
    }
}

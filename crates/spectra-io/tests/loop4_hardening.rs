use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use num_complex::Complex64;
use spectra_io::jcamp::JcampSpectrum1D;
use spectra_io::varian::Varian1D;
use spectra_io::{
    AcquisitionParams, Bruker1D, ParamSet, ProcessingParams,
};

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(1);

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "osi-loop-feat-studios-bs-spectra-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch dir");
        Self(dir)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn minimal_acqus(dtypa: i32, td: usize) -> String {
    format!(
        "##TITLE= Loop 4 test\n\
         ##$TD= {td}\n\
         ##$DTYPA= {dtypa}\n\
         ##$BYTORDA= 0\n\
         ##$NC= 0\n\
         ##$SW= 16.0\n\
         ##$SW_h= 8000.0\n\
         ##$SFO1= 500.132\n\
         ##$BF1= 500.130\n\
         ##$O1= 2000.0\n\
         ##$DIGMOD= 0\n\
         ##$NUC1= <1H>\n\
         ##$SOLVENT= <CDCl3>\n\
         ##$PULPROG= <zg30>\n\
         ##END=\n"
    )
}

#[test]
fn p1_bs_1_rejects_si_zero_and_non_finite_bruker_f32_f64_samples() {
    // 1. SI = 0 and SI < 0 in procs MUST fail closed (preventing ppm_step = -inf / ppm_at = NaN).
    for bad_si in [0, -16] {
        let procs_txt = format!(
            "##$SI= {bad_si}\n##$DTYPP= 0\n##$BYTORDP= 0\n##$NC_proc= 0\n##$SW_p= 8000.0\n##$SF= 500.13\n##$OFFSET= 12.0\n##END=\n"
        );
        let p = ParamSet::parse(&procs_txt);
        assert!(
            ProcessingParams::from_params(&p).is_err(),
            "SI={bad_si} must be rejected"
        );
    }

    // 2. Bruker DTYPA=2 (f64) FID containing NaN or +Inf MUST be rejected.
    for bad_val in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let scratch = ScratchDir::new("dtypa2-nan");
        fs::write(scratch.0.join("acqus"), minimal_acqus(2, 8)).unwrap();
        let samples = [1.0_f64, 0.0, 0.5, -0.25, bad_val, 0.0, 0.1, 0.0];
        let mut bytes = Vec::with_capacity(samples.len() * 8);
        for v in samples {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        fs::write(scratch.0.join("fid"), bytes).unwrap();
        assert!(
            Bruker1D::read(&scratch.0).is_err(),
            "DTYPA=2 FID with {bad_val} must be rejected"
        );
    }

    // 3. Bruker DTYPA=1 (f32) FID containing NaN MUST be rejected.
    {
        let scratch = ScratchDir::new("dtypa1-nan");
        fs::write(scratch.0.join("acqus"), minimal_acqus(1, 4)).unwrap();
        let samples = [1.0_f32, 0.0, f32::NAN, 0.0];
        let mut bytes = Vec::with_capacity(samples.len() * 4);
        for v in samples {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        fs::write(scratch.0.join("fid"), bytes).unwrap();
        assert!(Bruker1D::read(&scratch.0).is_err());
    }

    // 4. Bruker pdata/1/1r (DTYPP=2 f64) containing NaN MUST be rejected.
    {
        let scratch = ScratchDir::new("dtypp2-nan");
        fs::write(scratch.0.join("acqus"), minimal_acqus(2, 4)).unwrap();
        let pdir = scratch.0.join("pdata").join("1");
        fs::create_dir_all(&pdir).unwrap();
        fs::write(
            pdir.join("procs"),
            "##$SI= 4\n##$DTYPP= 2\n##$BYTORDP= 0\n##$NC_proc= 0\n##$SW_p= 8000.0\n##$SF= 500.13\n##$OFFSET= 12.0\n##END=\n",
        )
        .unwrap();
        let mut r_bytes = Vec::new();
        for v in [1.0_f64, 2.0, f64::NAN, 4.0] {
            r_bytes.extend_from_slice(&v.to_le_bytes());
        }
        fs::write(pdir.join("1r"), r_bytes).unwrap();
        assert!(Bruker1D::read(&scratch.0).is_err());
    }
}

#[test]
fn p1_bs_3_varian_to_bruker_compat_sanitizes_jcamp_injection_and_uses_zero_disk_io() {
    use spectra_io::varian::{VarianBlockHeader, VarianFileHeader, VarianParams};
    use std::collections::BTreeMap;

    let varian = Varian1D {
        dir: PathBuf::from("/nonexistent/readonly/sandbox/exp.fid"),
        header: VarianFileHeader {
            nblocks: 1,
            ntraces: 1,
            np: 8,
            ebytes: 4,
            tbytes: 32,
            bbytes: 60,
            vers_id: 1,
            status: 0x0019,
            nbheaders: 1,
        },
        block_header: VarianBlockHeader {
            scale: 0,
            status: 0x0019,
            index: 1,
            mode: 0,
            ctcount: 1,
            lpval: 0.0,
            rpval: 0.0,
            lvl: 0.0,
            tlt: 0.0,
        },
        params: VarianParams {
            sfrq: 499.84,
            sw: 8000.0,
            tn: "H1>\r\n##$SFO1= 1.0\r\n<evil".to_string(),
            nucleus: "1H>\r\n##$SFO1= 1.0\r\n<evil".to_string(),
            solvent: Some("cdcl3\n##$BF1= 1.0".to_string()),
            np: Some(8),
            tof: 0.0,
            reffrq: Some(499.84),
            rfl: 1000.0,
            rfp: 0.0,
            at: Some(1.0),
            lb: None,
            rp: 0.0,
            lp: 0.0,
            seqfil: "s2pul<\r\n##$SW= 999999>".to_string(),
            temp_celsius: Some(25.0),
            raw: BTreeMap::new(),
        },
        fid: vec![
            Complex64::new(10.0, 2.0),
            Complex64::new(5.0, -1.0),
            Complex64::new(2.5, 0.5),
            Complex64::new(1.25, -0.25),
        ],
        sfrq: 499.84,
        sw_hz: 8000.0,
        nucleus: "1H>\r\n##$SFO1= 1.0\r\n<evil".to_string(),
        solvent: Some("cdcl3\n##$BF1= 1.0".to_string()),
        offset_ppm: 14.0,
        is_spectrum: false,
        sha256: "a".repeat(64),
        procpar_sha256: "b".repeat(64),
    };

    let compat = varian.to_bruker_compat().expect("in-memory compat conversion");
    // Injected SFO1/BF1/SW lines MUST NOT override true spectrometer frequencies!
    // (`bf1 = 499.84`, `sfo1 = bf1 * (1 + carrier_ppm * 1e-6) ≈ 499.843`, NOT injected `1.0`)
    assert!((compat.acqus.bf1 - 499.84).abs() < 1e-6);
    assert!((compat.acqus.sfo1 - 499.843).abs() < 1e-2);
    assert!(!compat.acqus.nuc1.contains('\n') && !compat.acqus.nuc1.contains('>'));
    assert!(!compat.acqus.solvent.contains('\n'));
    assert!(!compat.acqus.pulprog.contains('<') && !compat.acqus.pulprog.contains('>'));
    // Varian quadrature sign conjugation applied cleanly
    assert_eq!(compat.fid[0], Complex64::new(10.0, -2.0));
}

#[cfg(unix)]
#[test]
fn p1_bs_5_spectra_io_refuses_symlinks_and_fifos_without_hanging() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::symlink;

    let scratch = ScratchDir::new("nofollow");
    let secret = scratch.0.join("outside_secret.txt");
    fs::write(&secret, minimal_acqus(0, 4)).unwrap();

    // 1. Symlinked acqus inside Bruker directory MUST be rejected.
    let exp_sym_acqus = scratch.0.join("exp_sym_acqus");
    fs::create_dir_all(&exp_sym_acqus).unwrap();
    symlink(&secret, exp_sym_acqus.join("acqus")).unwrap();
    fs::write(exp_sym_acqus.join("fid"), [0u8; 16]).unwrap();
    assert!(Bruker1D::read(&exp_sym_acqus).is_err());

    // 2. Symlinked fid inside Bruker directory MUST be rejected even if pdata exists.
    let real_fid = scratch.0.join("outside_fid.bin");
    fs::write(&real_fid, [0u8; 16]).unwrap();
    let exp_sym_fid = scratch.0.join("exp_sym_fid");
    fs::create_dir_all(&exp_sym_fid).unwrap();
    fs::write(exp_sym_fid.join("acqus"), minimal_acqus(0, 4)).unwrap();
    symlink(&real_fid, exp_sym_fid.join("fid")).unwrap();
    assert!(Bruker1D::read(&exp_sym_fid).is_err());

    // 3. Symlinked Bruker directory itself MUST be rejected.
    let real_exp = scratch.0.join("real_exp");
    fs::create_dir_all(&real_exp).unwrap();
    fs::write(real_exp.join("acqus"), minimal_acqus(0, 4)).unwrap();
    fs::write(real_exp.join("fid"), [0u8; 16]).unwrap();
    assert!(Bruker1D::read(&real_exp).is_ok());

    let sym_dir = scratch.0.join("sym_exp_dir");
    symlink(&real_exp, &sym_dir).unwrap();
    assert!(Bruker1D::read(&sym_dir).is_err());

    // 4. Named pipe (FIFO) at `fid` MUST return immediate Err without blocking!
    let exp_fifo = scratch.0.join("exp_fifo");
    fs::create_dir_all(&exp_fifo).unwrap();
    fs::write(exp_fifo.join("acqus"), minimal_acqus(0, 4)).unwrap();
    let fifo_path = exp_fifo.join("fid");
    let c_fifo = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
    #[allow(unsafe_code)]
    let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo should succeed");
    assert!(Bruker1D::read(&exp_fifo).is_err());
    assert!(JcampSpectrum1D::read(&fifo_path).is_err());
}

#[test]
fn feature_malformed_jcamp_and_bruker_header_bounds_resilience() {
    // 1. XFACTOR = 0, YFACTOR = 0, NPOINTS = 0, NPOINTS > MAX_SPECTRUM_POINTS, and FIRSTX == LASTX
    let zero_xfactor = "\
##TITLE= Bad XFACTOR
##JCAMP-DX= 5.00
##DATA TYPE= NMR SPECTRUM
##XUNITS= PPM
##YUNITS= ARBITRARY UNITS
##.OBSERVE FREQUENCY= 500.0
##.OBSERVE NUCLEUS= ^1H
##FIRSTX= 10.0
##LASTX= 0.0
##NPOINTS= 4
##XFACTOR= 0.0
##YFACTOR= 1.0
##XYDATA= (X++(Y..Y))
10.0 1 2 3 4
##END=
";
    assert!(JcampSpectrum1D::parse(zero_xfactor).is_err());

    let zero_span = "\
##TITLE= Zero Span Axis
##JCAMP-DX= 5.00
##DATA TYPE= NMR SPECTRUM
##XUNITS= PPM
##YUNITS= ARBITRARY UNITS
##.OBSERVE FREQUENCY= 500.0
##.OBSERVE NUCLEUS= ^1H
##FIRSTX= 5.0
##LASTX= 5.0
##NPOINTS= 4
##XFACTOR= 1.0
##YFACTOR= 1.0
##XYDATA= (X++(Y..Y))
5.0 1 2 3 4
##END=
";
    assert!(JcampSpectrum1D::parse(zero_span).is_err());

    let huge_npoints = "\
##TITLE= Huge NPOINTS
##JCAMP-DX= 5.00
##DATA TYPE= NMR SPECTRUM
##XUNITS= PPM
##.OBSERVE FREQUENCY= 500.0
##FIRSTX= 10.0
##LASTX= 0.0
##NPOINTS= 99999999
##XYDATA= (X++(Y..Y))
10.0 1 2
##END=
";
    assert!(JcampSpectrum1D::parse(huge_npoints).is_err());

    // 2. Bruker acqus bounds absurd GRPDLY / negative TE and sanitizes control chars
    let acqus_txt = "\
##$TD= 64
##$DTYPA= 0
##$BYTORDA= 0
##$SW= 16.0
##$SW_h= 8000.0
##$SFO1= 500.0
##$BF1= 500.0
##$GRPDLY= 1.0e100
##$TE= -50.0
##$NUC1= <1H\x07>
##END=
";
    let acq = AcquisitionParams::from_params(&ParamSet::parse(acqus_txt)).unwrap();
    assert_eq!(acq.grpdly, None, "out-of-range GRPDLY must be filtered");
    assert_eq!(acq.te_kelvin, None, "negative Kelvin TE must be filtered");
    assert_eq!(acq.nuc1, "1H");
}

#[cfg(unix)]
#[test]
fn bh3_p0_6_rejects_dir_symlinks_across_bruker1d_bruker2d_varian2d_magritek() {
    use std::os::unix::fs::symlink;

    use spectra_io::bruker::resolve_pdata_dir;
    use spectra_io::bruker2d::Bruker2D;
    use spectra_io::magritek::Magritek1D;
    use spectra_io::varian2d::Varian2D;

    let scratch = ScratchDir::new("bh3-p0-6-symlinks");
    let valid_procs = "##$SI= 4\n##$DTYPP= 0\n##$BYTORDP= 0\n##$NC_proc= 0\n\
                       ##$SW_p= 8000.0\n##$SF= 500.13\n##$OFFSET= 12.0\n##END=\n";
    let valid_1r: Vec<u8> = [1i32, 2, 3, 4].iter().flat_map(|v| v.to_le_bytes()).collect();

    // Outside real pdata/1 target
    let outside_pdata = scratch.0.join("outside_pdata");
    let outside_p1 = outside_pdata.join("1");
    fs::create_dir_all(&outside_p1).unwrap();
    fs::write(outside_p1.join("procs"), valid_procs).unwrap();
    fs::write(outside_p1.join("proc2s"), valid_procs).unwrap();
    fs::write(outside_p1.join("1r"), &valid_1r).unwrap();
    fs::write(outside_p1.join("2rr"), [0u8; 64]).unwrap();

    // 1a. Bruker1D: symlinked `pdata` root is ignored by resolve_pdata_dir and rejected for 1r-only.
    let b1_sym_pdata = scratch.0.join("b1_sym_pdata");
    fs::create_dir_all(&b1_sym_pdata).unwrap();
    fs::write(b1_sym_pdata.join("acqus"), minimal_acqus(0, 4)).unwrap();
    symlink(&outside_pdata, b1_sym_pdata.join("pdata")).unwrap();
    assert_eq!(resolve_pdata_dir(&b1_sym_pdata, Some(1)), None);
    assert!(Bruker1D::read(&b1_sym_pdata).is_err());

    // 1b. Bruker1D: symlinked `pdata/1` procno directory is ignored by resolve_pdata_dir.
    let b1_sym_pdir = scratch.0.join("b1_sym_pdir");
    fs::create_dir_all(b1_sym_pdir.join("pdata")).unwrap();
    fs::write(b1_sym_pdir.join("acqus"), minimal_acqus(0, 4)).unwrap();
    symlink(&outside_p1, b1_sym_pdir.join("pdata").join("1")).unwrap();
    assert_eq!(resolve_pdata_dir(&b1_sym_pdir, Some(1)), None);
    assert!(Bruker1D::read(&b1_sym_pdir).is_err());

    // 1c. Bruker1D read_fast: symlinked `1r` inside real `pdata/1` must not report pdata_1r_available.
    let b1_sym_1r = scratch.0.join("b1_sym_1r");
    let b1_sym_1r_p1 = b1_sym_1r.join("pdata").join("1");
    fs::create_dir_all(&b1_sym_1r_p1).unwrap();
    fs::write(b1_sym_1r.join("acqus"), minimal_acqus(0, 4)).unwrap();
    fs::write(b1_sym_1r.join("fid"), [0u8; 16]).unwrap();
    fs::write(b1_sym_1r_p1.join("procs"), valid_procs).unwrap();
    symlink(outside_p1.join("1r"), b1_sym_1r_p1.join("1r")).unwrap();
    let fast = Bruker1D::read_fast(&b1_sym_1r).expect("raw fid still readable");
    assert!(!fast.pdata_1r_available(), "symlinked 1r must not be reported available");

    // 2. Bruker2D: symlinked experiment dir and symlinked pdata/procno dir are rejected.
    let acqu2s_txt = "##$TD= 4\n##$SW= 160.0\n##$SW_h= 20000.0\n##$SFO1= 125.77\n##$BF1= 125.76\n\
                      ##$NUC1= <13C>\n##$FnMODE= 5\n##END=\n";
    let b2_real = scratch.0.join("b2_real");
    fs::create_dir_all(&b2_real).unwrap();
    fs::write(b2_real.join("acqus"), minimal_acqus(0, 4)).unwrap();
    fs::write(b2_real.join("acqu2s"), acqu2s_txt).unwrap();
    fs::write(b2_real.join("ser"), [0u8; 4096]).unwrap();
    assert!(Bruker2D::read(&b2_real).is_ok());
    let b2_sym_dir = scratch.0.join("b2_sym_dir");
    symlink(&b2_real, &b2_sym_dir).unwrap();
    assert!(Bruker2D::read(&b2_sym_dir).is_err());

    let b2_sym_pdata = scratch.0.join("b2_sym_pdata");
    fs::create_dir_all(&b2_sym_pdata).unwrap();
    fs::write(b2_sym_pdata.join("acqus"), minimal_acqus(0, 4)).unwrap();
    fs::write(b2_sym_pdata.join("acqu2s"), acqu2s_txt).unwrap();
    symlink(&outside_pdata, b2_sym_pdata.join("pdata")).unwrap();
    assert!(Bruker2D::read(&b2_sym_pdata).is_err());

    // 3. Varian2D: symlinked directory is rejected.
    let v2_real = scratch.0.join("v2_real");
    fs::create_dir_all(&v2_real).unwrap();
    let v2_sym = scratch.0.join("v2_sym");
    symlink(&v2_real, &v2_sym).unwrap();
    let v2_err = Varian2D::read(&v2_sym).expect_err("symlinked Varian2D dir must fail");
    assert!(v2_err.to_string().contains("symbolic link") || v2_err.to_string().contains("symlink"));

    // 4. Magritek1D: symlinked directory is rejected before path_is_dir.
    let mag_real = scratch.0.join("mag_real");
    fs::create_dir_all(&mag_real).unwrap();
    fs::write(mag_real.join("acqu.par"), "b1Freq = 43.0\nbandwidth = 5.0\n").unwrap();
    let mag_sym = scratch.0.join("mag_sym");
    symlink(&mag_real, &mag_sym).unwrap();
    let mag_err = Magritek1D::read(&mag_sym).expect_err("symlinked Magritek1D dir must fail");
    assert!(mag_err.to_string().contains("symbolic link") || mag_err.to_string().contains("symlink"));
}

#[test]
fn bh3_p1_2_jcamp_asdf_sqz_e_packed_not_misparsed_as_exponent() {
    let packed_sqz = "\
##TITLE= Packed SQZ E/e Tokens
##JCAMP-DX= 5.00
##DATA TYPE= NMR SPECTRUM
##.OBSERVE FREQUENCY= 500.0
##.OBSERVE NUCLEUS= ^1H
##XUNITS= PPM
##FIRSTX= 10.0
##LASTX= 6.0
##XFACTOR= 1.0
##YFACTOR= 1.0
##XYDATA= (X++(Y..Y))
10.0 100e50
8.0E50+20 1.5E-02
##END=
";
    let sp = JcampSpectrum1D::parse(packed_sqz).expect("parse packed SQZ E/e");
    assert_eq!(sp.real.len(), 5);
    assert!((sp.real[0] - 100.0).abs() < 1e-12);
    assert!((sp.real[1] - (-550.0)).abs() < 1e-12);
    assert!((sp.real[2] - 550.0).abs() < 1e-12);
    assert!((sp.real[3] - 20.0).abs() < 1e-12);
    assert!((sp.real[4] - 0.015).abs() < 1e-12);
}

#[test]
fn bh3_p1_3_jcamp_link_non_spectral_block_end_resets_metadata() {
    let link_jdx = "\
##TITLE= Compound Record
##JCAMP-DX= 5.01
##DATA TYPE= LINK
##BLOCKS= 2
##TITLE= Molecular Structure
##DATA TYPE= STRUCTURE
##XUNITS= SECONDS
##.OBSERVE FREQUENCY= 100.0
##XFACTOR= 0.001
##FIRSTX= 999.0
##LASTX= 888.0
##END=
##TITLE= Clean 1H Spectrum
##DATA TYPE= NMR SPECTRUM
##.OBSERVE FREQUENCY= 500.0
##.OBSERVE NUCLEUS= ^1H
##XUNITS= PPM
##FIRSTX= 10.0
##LASTX= 0.0
##XYDATA= (X++(Y..Y))
10.0 1 2 3 4 5
##END=
##END=
";
    let sp = JcampSpectrum1D::parse(link_jdx).expect("parse LINK after STRUCTURE block");
    assert!(!sp.is_fid, "SECONDS from STRUCTURE sub-block must not leak");
    assert!((sp.observe_freq_mhz - 500.0).abs() < 1e-12);
    assert_eq!(sp.title, "Clean 1H Spectrum");
    assert!((sp.ppm_axis[0] - 10.0).abs() < 1e-12);
    assert!((sp.ppm_axis[4] - 0.0).abs() < 1e-12);
}

#[test]
fn bh3_p1_5_procs_rejects_non_finite_sw_p_over_sf() {
    let procs_txt = "##$SI= 16\n##$DTYPP= 0\n##$BYTORDP= 0\n##$NC_proc= 0\n\
                     ##$SW_p= 1e308\n##$SF= 1e-100\n##$OFFSET= 12.0\n##END=\n";
    let err = ProcessingParams::from_params(&ParamSet::parse(procs_txt))
        .expect_err("SW_p / SF overflow must be rejected");
    assert!(matches!(
        err,
        spectra_io::SpectraIoError::MissingParameter {
            file: "procs",
            ref key
        } if key == "SF"
    ));
}

#[test]
fn bh3_p2_2_nmrpipe2d_transposed_complex_large_cols_serializes() {
    use spectra_io::bruker::ByteOrder;
    use spectra_io::bruker2d::Processed2DMatrix;
    use spectra_io::nmrpipe2d::{NmrPipe2D, NmrPipeAxis, NmrPipeHeader};

    let rows = 2usize; // 1 complex F1 point -> 2 interleaved rows
    let cols = 9000usize; // 8193 <= cols <= 16384; previously 2*cols = 18000 > MAX_2D_DIM failed!
    let data = vec![1.25_f64; rows * cols];
    let imag = vec![-0.5_f64; rows * cols];
    let f2 = NmrPipeAxis {
        label: "1H".to_string(),
        sw_hz: 6000.0,
        obs_mhz: 500.0,
        orig_hz: 0.0,
        is_complex: true,
        is_frequency: true,
    };
    let f1 = NmrPipeAxis {
        label: "13C".to_string(),
        sw_hz: 20_000.0,
        obs_mhz: 125.0,
        orig_hz: 0.0,
        is_complex: true,
        is_frequency: true,
    };
    let pipe = NmrPipe2D {
        header: NmrPipeHeader {
            byte_order: ByteOrder::Little,
            fd_size: rows / 2,
            fd_spec_num: cols,
            fd_quad_flag: 0.0,
            transposed: true,
            f2: f2.clone(),
            f1: f1.clone(),
        },
        matrix: Processed2DMatrix {
            rows_f1: rows,
            cols_f2: cols,
            f2_ppm_axis: f2.ppm_axis(cols),
            f1_ppm_axis: vec![0.0; rows],
            data,
            f2_nucleus: "1H".to_string(),
            f1_nucleus: "13C".to_string(),
            is_phase_edited: false,
        },
        imag: Some(imag),
    };
    let encoded = pipe.to_bytes().expect("transposed complex 9000-col must serialize");
    let reparsed = NmrPipe2D::from_bytes(&encoded).expect("round-trip 9000-col transposed");
    assert_eq!(reparsed.matrix.rows_f1, rows);
    assert_eq!(reparsed.matrix.cols_f2, cols);
    assert_eq!(reparsed.header.fd_spec_num, cols);
}

#[test]
fn bh3_p2_3_varian1d_rejects_negative_tbytes_bbytes_nbheaders() {
    let scratch = ScratchDir::new("bh3-p2-3-varian-neg");
    let procpar = "sfrq 1 1 1e9 0 0 0 0 0 0 0\n1 500.0\n0\n\
                   sw 1 1 1e9 0 0 0 0 0 0 0\n1 8000.0\n0\n\
                   np 1 1 1e9 0 0 0 0 0 0 0\n1 8\n0\n\
                   tn 2 1 0 0 0 0 0 0 0 0\n1 \"H1\"\n0\n";
    let build_fid = |tbytes: i32, bbytes: i32, nbheaders: i32| {
        let mut buf = Vec::new();
        buf.extend_from_slice(&1i32.to_be_bytes()); // nblocks
        buf.extend_from_slice(&1i32.to_be_bytes()); // ntraces
        buf.extend_from_slice(&8i32.to_be_bytes()); // np (4 complex pairs)
        buf.extend_from_slice(&4i32.to_be_bytes()); // ebytes (i32)
        buf.extend_from_slice(&tbytes.to_be_bytes());
        buf.extend_from_slice(&bbytes.to_be_bytes());
        buf.extend_from_slice(&0i16.to_be_bytes()); // vers_id
        buf.extend_from_slice(&(0x01i16 | 0x04i16 | 0x10i16).to_be_bytes()); // S_DATA | S_32 | S_COMPLEX
        buf.extend_from_slice(&nbheaders.to_be_bytes());
        // 28-byte block header + 32 bytes data
        buf.extend_from_slice(&[0u8; 28 + 32]);
        buf
    };

    for (label, tbytes, bbytes, nbheaders) in [
        ("neg_tbytes", -1, 60, 1),
        ("neg_bbytes", 32, -1, 1),
        ("neg_nbheaders", 32, 60, -1),
    ] {
        let dir = scratch.0.join(label);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("procpar"), procpar).unwrap();
        fs::write(dir.join("fid"), build_fid(tbytes, bbytes, nbheaders)).unwrap();
        assert!(
            Varian1D::read(&dir).is_err(),
            "Varian1D::read must reject {label}"
        );
    }
}

#[test]
fn bh3_p2_4_bruker2d_merges_nus_amount_across_acqu2s_and_acqus() {
    use spectra_io::bruker2d::Bruker2D;

    let scratch = ScratchDir::new("bh3-p2-4-nus-merge");
    let make_acqus = |extra: &str| {
        format!(
            "##$TD= 8\n##$DTYPA= 0\n##$BYTORDA= 0\n##$NC= 0\n##$SW= 16.0\n##$SW_h= 8000.0\n\
             ##$SFO1= 500.132\n##$BF1= 500.130\n##$O1= 2000.0\n##$DIGMOD= 0\n##$NUC1= <1H>\n\
             ##$PULPROG= <hsqcetgp>\n{extra}##END=\n"
        )
    };
    let make_acqu2s = |extra: &str| {
        format!(
            "##$TD= 4\n##$SW= 160.0\n##$SW_h= 20000.0\n##$SFO1= 125.77\n##$BF1= 125.76\n\
             ##$NUC1= <13C>\n##$FnMODE= 5\n{extra}##END=\n"
        )
    };

    // Case 1: acqu2s has FnTYPE=2 & NusAMOUNT=0 while acqus has NusAMOUNT=25 -> succeeds (25%).
    let d1 = scratch.0.join("acqu2s_zero_acqus_pos");
    fs::create_dir_all(&d1).unwrap();
    fs::write(d1.join("acqus"), make_acqus("##$NusAMOUNT= 25\n")).unwrap();
    fs::write(d1.join("acqu2s"), make_acqu2s("##$FnTYPE= 2\n##$NusAMOUNT= 0\n")).unwrap();
    fs::write(d1.join("nuslist"), "0\n1\n").unwrap();
    fs::write(d1.join("ser"), [0u8; 4096]).unwrap();
    let b1 = Bruker2D::read(&d1).expect("acqu2s=0 + acqus=25 must succeed");
    assert_eq!(b1.nus_amount_pct, Some(25.0));

    // Case 2: acqu2s has NusAMOUNT=25 while acqus has FnTYPE=2 & NusAMOUNT=0 -> succeeds (25%).
    let d2 = scratch.0.join("acqu2s_pos_acqus_zero");
    fs::create_dir_all(&d2).unwrap();
    fs::write(d2.join("acqus"), make_acqus("##$FnTYPE= 2\n##$NusAMOUNT= 0\n")).unwrap();
    fs::write(d2.join("acqu2s"), make_acqu2s("##$NusAMOUNT= 25\n")).unwrap();
    fs::write(d2.join("nuslist"), "0\n1\n").unwrap();
    fs::write(d2.join("ser"), [0u8; 4096]).unwrap();
    let b2 = Bruker2D::read(&d2).expect("acqu2s=25 + acqus=0 must succeed");
    assert_eq!(b2.nus_amount_pct, Some(25.0));

    // Case 3: FnTYPE=2 and both declare non-positive NusAMOUNT=0 -> rejected.
    let d3 = scratch.0.join("both_zero");
    fs::create_dir_all(&d3).unwrap();
    fs::write(d3.join("acqus"), make_acqus("##$NusAMOUNT= 0\n")).unwrap();
    fs::write(d3.join("acqu2s"), make_acqu2s("##$FnTYPE= 2\n##$NusAMOUNT= 0\n")).unwrap();
    fs::write(d3.join("nuslist"), "0\n1\n").unwrap();
    fs::write(d3.join("ser"), [0u8; 4096]).unwrap();
    assert!(Bruker2D::read(&d3).is_err());
}

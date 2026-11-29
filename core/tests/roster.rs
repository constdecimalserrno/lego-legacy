//! Generic `core::roster` lookup, image judging, and MIDI bank discovery tests.
//!
//! Strictly title-agnostic (Golden Rule 4): every test uses synthetic [`Title`]
//! and [`EntryImage`] fixtures with zero concrete game titles or disc rips.
//! Cross-title real-disc roster/cabinet invariants live in `crates/catalog/tests/`.

use lego_legacy_core::hash;
use lego_legacy_core::roster::{self, Found};
use lego_legacy_core::title::{Declared, EntryImage, Kept};
use lego_legacy_core::Title;

const SYNTHETIC_IMAGE: EntryImage = EntryImage {
    disc_dir: "synthetic-disc",
    pressing: "synthetic-pressing",
    path: "GAME.EXE",
    kept: Kept::Loose,
    sha256: "0000000000000000000000000000000000000000000000000000000000000000",
    why: "synthetic test fixture",
};

const SYNTHETIC_TITLE: Title = Title {
    key: "synthetic-title",
    name: "Synthetic Title",
    image: SYNTHETIC_IMAGE,
    ..Title::STUB
};

/// Build a minimal valid 32-bit x86 PE image with the given section names.
fn synthetic_pe(section_names: &[&[u8; 8]]) -> Vec<u8> {
    let pe_off: usize = 0x80;
    let opt_size: usize = 0x60;
    let table_off = pe_off + 24 + opt_size;
    let total = table_off + section_names.len() * 40;
    let mut bytes = vec![0u8; total];
    bytes[0..2].copy_from_slice(b"MZ");
    bytes[0x3c..0x40].copy_from_slice(&(pe_off as u32).to_le_bytes());
    bytes[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");
    // Machine = IMAGE_FILE_MACHINE_I386 (0x014c)
    bytes[pe_off + 4..pe_off + 6].copy_from_slice(&0x014cu16.to_le_bytes());
    // NumberOfSections
    bytes[pe_off + 6..pe_off + 8].copy_from_slice(&(section_names.len() as u16).to_le_bytes());
    // SizeOfOptionalHeader
    bytes[pe_off + 20..pe_off + 22].copy_from_slice(&(opt_size as u16).to_le_bytes());
    // Optional header magic = PE32 (0x010b)
    bytes[pe_off + 24..pe_off + 26].copy_from_slice(&0x010bu16.to_le_bytes());
    for (i, name) in section_names.iter().enumerate() {
        let at = table_off + i * 40;
        bytes[at..at + 8].copy_from_slice(*name);
    }
    bytes
}

#[test]
fn judge_classifies_runnable_wrong_bytes_and_wrapped_images() {
    let payload = b"synthetic unwrapped executable bytes";
    let digest = Box::leak(hash::sha256_hex(payload).into_boxed_str());
    let matching = EntryImage {
        sha256: digest,
        ..SYNTHETIC_IMAGE
    };

    let ok = roster::judge(&matching, payload);
    assert_eq!(
        ok,
        Found::Runnable {
            pressing: "synthetic-pressing".to_owned()
        }
    );
    assert!(ok.to_string().contains("ready"));

    let wrong = roster::judge(&matching, b"different bytes");
    match &wrong {
        Found::WrongBytes { pressing, found } => {
            assert_eq!(pressing, "synthetic-pressing");
            assert_eq!(found, &hash::sha256_hex(b"different bytes"));
        }
        other => panic!("expected WrongBytes, got {other}"),
    }
    assert!(wrong.to_string().contains("holds different bytes"));

    // A SafeDisc-wrapped PE (`.txt` + `.txt2`) is named as Wrapped BEFORE hashing,
    // even if its SHA-256 matches nothing (or matches the declared hash).
    let wrapped_pe = synthetic_pe(&[b".txt\0\0\0\0", b".txt2\0\0\0"]);
    let wrapped_digest = Box::leak(hash::sha256_hex(&wrapped_pe).into_boxed_str());
    let wrapped_img = EntryImage {
        sha256: wrapped_digest,
        ..SYNTHETIC_IMAGE
    };
    let wrapped = roster::judge(&wrapped_img, &wrapped_pe);
    assert_eq!(
        wrapped,
        Found::Wrapped {
            pressing: "synthetic-pressing".to_owned(),
            scheme: "SafeDisc".to_owned(),
        }
    );
    assert!(wrapped.to_string().contains("will not be run"));
}

#[test]
fn a_pressing_that_is_not_there_says_where_it_looked() {
    let absent = Title {
        image: EntryImage {
            pressing: "no-such-pressing",
            ..SYNTHETIC_IMAGE
        },
        ..SYNTHETIC_TITLE
    };
    match roster::look_for(&absent) {
        Found::Absent { looked_at } => {
            assert!(
                looked_at.contains("no-such-pressing"),
                "looked at {looked_at}"
            );
        }
        other => panic!("found {other} instead of saying where it looked"),
    }
}

/// A damaged rip whose volume descriptor is sound, with a root directory of
/// `len` bytes at sector 17 that starts with `record`.
fn damaged_rip(name: &str, len: u32, record: &[u8]) -> std::path::PathBuf {
    let mut image = vec![0u8; 18 * 2048];
    let pvd = 16 * 2048;
    image[pvd] = 1;
    image[pvd + 1..pvd + 6].copy_from_slice(b"CD001");
    image[pvd + 156 + 2..pvd + 156 + 6].copy_from_slice(&17u32.to_le_bytes());
    image[pvd + 156 + 10..pvd + 156 + 14].copy_from_slice(&len.to_le_bytes());
    image[17 * 2048..17 * 2048 + record.len()].copy_from_slice(record);
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::write(&path, image).expect("the rip is written");
    path
}

#[test]
fn a_damaged_rip_is_refused_by_name_rather_than_read_past() {
    // A record twenty bytes long, shorter than the thirty-three every record
    // starts with; and a root directory two gigabytes long, in an image of
    // thirty-six kilobytes.
    let truncated = damaged_rip("truncated-record.iso", 2048, &[20]);
    let enormous = damaged_rip("enormous-directory.iso", 0x8000_0000, &[]);
    for path in [truncated, enormous] {
        let mut iso = lego_legacy_core::disc::Iso::open(&path).expect("the descriptor is sound");
        let err = iso
            .list("")
            .expect_err("the directory is damaged")
            .to_string();
        assert!(
            err.contains(&path.display().to_string()) && err.contains("ripped again"),
            "names the image and says what to do: {err}"
        );
    }
}

/// The launcher lists a damaged rip as damaged, not as missing.
#[test]
fn a_damaged_rip_is_listed_as_damaged() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("listed-damaged");
    std::fs::create_dir_all(dir.join("x")).expect("the directory is made");
    damaged_rip("listed-damaged/x/x.iso", 2048, &[20]);
    let damaged = Title {
        image: EntryImage {
            // An absolute directory, which the game-data root joins as itself.
            disc_dir: Box::leak(dir.display().to_string().into_boxed_str()),
            pressing: "x",
            ..SYNTHETIC_IMAGE
        },
        ..SYNTHETIC_TITLE
    };
    match roster::look_for(&damaged) {
        Found::Unreadable { why } => assert!(why.contains("ripped again"), "{why}"),
        other => panic!("found {other} instead of saying the rip is damaged"),
    }
}

/// Without any game disc, `find_bank` reports empty declarations, missing
/// pressings (singular and plural), and damaged or non-ISO rips joined in
/// order.
#[test]
fn find_bank_reports_missing_and_damaged_rips_without_a_disc() {
    assert_eq!(
        roster::find_bank(&[]).unwrap_err(),
        "no bank pressings declared"
    );
    let missing = [
        EntryImage {
            pressing: "no-such-pressing-a",
            ..SYNTHETIC_IMAGE
        },
        EntryImage {
            pressing: "no-such-pressing-b",
            ..SYNTHETIC_IMAGE
        },
    ];
    assert_eq!(
        roster::find_bank(&missing[..1]).unwrap_err(),
        "no rip of the no-such-pressing-a pressing"
    );
    assert_eq!(
        roster::find_bank(&missing).unwrap_err(),
        "no rip of the no-such-pressing-a, no-such-pressing-b pressings"
    );
    // One non-ISO file (fails to open) and one damaged ISO (fails to read).
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("bank-damaged");
    std::fs::create_dir_all(dir.join("bad-iso")).expect("dir");
    std::fs::create_dir_all(dir.join("bad-dir")).expect("dir");
    std::fs::write(dir.join("bad-iso/bad-iso.iso"), b"not an iso").expect("write");
    damaged_rip("bank-damaged/bad-dir/bad-dir.iso", 2048, &[20]);
    let disc_dir: &'static str = Box::leak(dir.display().to_string().into_boxed_str());
    let absent = EntryImage {
        pressing: "no-such-pressing-a",
        ..SYNTHETIC_IMAGE
    };
    let bad_open = EntryImage {
        disc_dir,
        pressing: "bad-iso",
        ..SYNTHETIC_IMAGE
    };
    let bad_read = EntryImage {
        disc_dir,
        pressing: "bad-dir",
        ..SYNTHETIC_IMAGE
    };
    let err = roster::find_bank(&[absent, bad_open, bad_read]).unwrap_err();
    assert!(
        err.contains("the bad-iso rip will not open:")
            && err.contains("; the bad-dir rip will not give it up:"),
        "both present-rip failures reported in order: {err}"
    );
}

/// `roster::look_for` enables Joliet before reading a subdirectory cabinet
/// entry image, and preserves CDFS `#144 q2` walls when a `joliet: true` title
/// looks up a primary-only 8.3 path (#427).
#[test]
fn look_for_reads_joliet_subdirectory_cabinet_and_surfaces_primary_only_wall() {
    const SECTOR: usize = 2048;
    fn record(name: &[u8], at: usize, len: usize, dir: bool) -> Vec<u8> {
        let mut r = vec![0u8; 33];
        r[2..6].copy_from_slice(&(at as u32).to_le_bytes());
        r[10..14].copy_from_slice(&(len as u32).to_le_bytes());
        r[25] = if dir { 2 } else { 0 };
        r[32] = name.len() as u8;
        r.extend_from_slice(name);
        r.resize(r.len().next_multiple_of(2), 0);
        r[0] = r.len() as u8;
        r
    }
    fn ucs2(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_be_bytes).collect()
    }

    // Minimal version 5 cabinet holding `game.bin` ("hello") in DATA1.CAB.
    let stored = [1, 5, 0, 0xfa, 0xff, b'h', b'e', b'l', b'l', b'o'];
    let mut data = vec![0u8; 16];
    let offset = data.len() as u32;
    data.extend_from_slice(&[stored.len() as u8, 0]);
    data.extend_from_slice(&stored);
    let compressed = (data.len() - offset as usize) as u32;
    let (descriptor, table) = (0x20usize, 0x60usize);
    let mut header = vec![0u8; table + 0x240];
    let mut put_u32 = |at: usize, v: u32| header[at..at + 4].copy_from_slice(&v.to_le_bytes());
    put_u32(0x04, 0x0100_5201);
    put_u32(0x0c, descriptor as u32);
    put_u32(descriptor + 0x0c, (table - descriptor) as u32);
    put_u32(descriptor + 0x1c, 1);
    put_u32(descriptor + 0x28, 1);
    put_u32(table, 0x1f0);
    put_u32(table + 4, 0x40);
    put_u32(table + 0x40, 0x200);
    put_u32(table + 0x4a, 5);
    put_u32(table + 0x4e, compressed);
    put_u32(table + 0x66, offset);
    header[..4].copy_from_slice(b"ISc(");
    header[table + 0x48] = 4;
    header[table + 0x200..table + 0x208].copy_from_slice(b"game.bin");

    // ISO with PVD dir `SUB_DIR` and Joliet dir `Sub Dir` holding the cabinet.
    let files: &[(&str, &[u8])] = &[("DATA1.HDR", &header), ("DATA1.CAB", &data)];
    let mut image = vec![0u8; (23 + files.len()) * SECTOR];
    image[16 * SECTOR] = 1;
    image[17 * SECTOR] = 2;
    image[18 * SECTOR] = 255;
    for d in [16, 17, 18] {
        image[d * SECTOR + 1..d * SECTOR + 6].copy_from_slice(b"CD001");
    }
    image[17 * SECTOR + 88..17 * SECTOR + 91].copy_from_slice(b"%/E");

    let pvd_root_rec = record(&[0], 19, SECTOR, true);
    image[16 * SECTOR + 156..16 * SECTOR + 156 + pvd_root_rec.len()].copy_from_slice(&pvd_root_rec);
    let mut pvd_root = pvd_root_rec;
    pvd_root.extend(record(&[1], 19, SECTOR, true));
    pvd_root.extend(record(b"SUB_DIR", 20, SECTOR, true));
    image[19 * SECTOR..19 * SECTOR + pvd_root.len()].copy_from_slice(&pvd_root);
    let mut pvd_sub = record(&[0], 20, SECTOR, true);
    pvd_sub.extend(record(&[1], 19, SECTOR, true));

    let jol_root_rec = record(&[0], 21, SECTOR, true);
    image[17 * SECTOR + 156..17 * SECTOR + 156 + jol_root_rec.len()].copy_from_slice(&jol_root_rec);
    let mut jol_root = jol_root_rec;
    jol_root.extend(record(&[1], 21, SECTOR, true));
    jol_root.extend(record(&ucs2("Sub Dir"), 22, SECTOR, true));
    image[21 * SECTOR..21 * SECTOR + jol_root.len()].copy_from_slice(&jol_root);
    let mut jol_sub = record(&[0], 22, SECTOR, true);
    jol_sub.extend(record(&[1], 21, SECTOR, true));

    for (n, (file, bytes)) in files.iter().enumerate() {
        let at = 23 + n;
        pvd_sub.extend(record(
            format!("{file};1").as_bytes(),
            at,
            bytes.len(),
            false,
        ));
        jol_sub.extend(record(&ucs2(&format!("{file};1")), at, bytes.len(), false));
        image[at * SECTOR..at * SECTOR + bytes.len()].copy_from_slice(bytes);
    }
    image[20 * SECTOR..20 * SECTOR + pvd_sub.len()].copy_from_slice(&pvd_sub);
    image[22 * SECTOR..22 * SECTOR + jol_sub.len()].copy_from_slice(&jol_sub);

    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("joliet-subdir-roster");
    std::fs::create_dir_all(dir.join("p")).expect("dir");
    std::fs::write(dir.join("p/p.iso"), image).expect("write iso");
    let disc_dir: &'static str = Box::leak(dir.display().to_string().into_boxed_str());
    let digest: &'static str = Box::leak(hash::sha256_hex(b"hello").into_boxed_str());

    let runnable = Title {
        image: EntryImage {
            disc_dir,
            pressing: "p",
            path: "game.bin",
            kept: Kept::Cabinet("Sub Dir"),
            sha256: digest,
            why: "synthetic Joliet subdirectory cabinet",
        },
        declared: Declared {
            joliet: true,
            ..Title::STUB.declared
        },
        ..SYNTHETIC_TITLE
    };
    assert_eq!(
        roster::look_for(&runnable),
        Found::Runnable {
            pressing: "p".to_owned()
        }
    );

    // Asking for the primary-only 8.3 directory under `joliet: true` must
    // surface the `#144 q2` CDFS wall rather than a generic NoSuchFile.
    let primary_only = Title {
        image: EntryImage {
            kept: Kept::Cabinet("SUB_DIR"),
            ..runnable.image
        },
        ..runnable
    };
    match roster::look_for(&primary_only) {
        Found::Unreadable { why } => assert!(
            why.contains("only the primary tree records") && why.contains("#144 q2"),
            "expected CDFS #144 q2 wall, got: {why}"
        ),
        other => panic!("expected Found::Unreadable with CDFS wall, got {other}"),
    }
}

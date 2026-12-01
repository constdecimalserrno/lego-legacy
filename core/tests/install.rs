//! The declared tree's archives, built damaged in the test rather than read
//! from a rip: a member that will not come out stops the run at a wall naming
//! the archive, the member and why, rather than reading as missing (#169).

use lego_legacy_core::cabinet::Cabinet;
use lego_legacy_core::disc::Iso;
use lego_legacy_core::install::Tree;
use lego_legacy_core::title::{Declared, EntryImage, Installed, Kept};
use lego_legacy_core::Title;

const ROOT: &str = "C:\\GAME";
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

/// A primary-tree disc whose root holds each named file starting at sector 20
/// (ECMA-119: the volume descriptor at 16, its terminator, and the root
/// directory at 18).
fn rip(name: &str, files: &[(&str, &[u8])]) -> Iso {
    let total_file_sectors: usize = files
        .iter()
        .map(|(_, bytes)| bytes.len().div_ceil(SECTOR).max(1))
        .sum();
    let mut image = vec![0u8; (20 + total_file_sectors) * SECTOR];
    image[16 * SECTOR] = 1;
    image[17 * SECTOR] = 255;
    for d in [16, 17] {
        image[d * SECTOR + 1..d * SECTOR + 6].copy_from_slice(b"CD001");
    }
    let root = record(&[0], 18, SECTOR, true);
    image[16 * SECTOR + 156..16 * SECTOR + 156 + root.len()].copy_from_slice(&root);
    let mut dir = root.clone();
    dir.extend(record(&[1], 18, SECTOR, true));
    let mut next_sector = 20;
    for (file, bytes) in files {
        let at = next_sector;
        next_sector += bytes.len().div_ceil(SECTOR).max(1);
        dir.extend(record(
            format!("{file};1").as_bytes(),
            at,
            bytes.len(),
            false,
        ));
        image[at * SECTOR..at * SECTOR + bytes.len()].copy_from_slice(bytes);
    }
    image[18 * SECTOR..18 * SECTOR + dir.len()].copy_from_slice(&dir);
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::write(&path, image).expect("the rip is written");
    Iso::open(&path).expect("the rip opens")
}

/// The wall a read left, which every caller's machine stops at.
fn wall_after(tree: &mut Tree, name: &str) -> String {
    assert_eq!(tree.read(&format!("{ROOT}\\{name}")), None, "{name}");
    let wall = tree.wall().unwrap_or_default();
    assert_eq!(tree.wall(), None, "a wall is taken once");
    wall
}

/// A version 5 cabinet (`DATA1.HDR`'s layout, as `cabinet.rs` reads it) of
/// `good.txt`, five bytes in one stored deflate block; `bad.txt`, whose one
/// chunk is a block of the type RFC 1951 reserves; `long.txt`, `good.txt`'s
/// data under a header that says six bytes; `ghost.txt`, no bytes under a
/// header that says forty; and `past.txt`, whose span runs past the end of its
/// data, `DATA1.CAB`, which is beside it.
fn cabinet() -> (Vec<u8>, Vec<u8>) {
    let stored = [1, 5, 0, 0xfa, 0xff, b'h', b'e', b'l', b'l', b'o'];
    let mut good = vec![stored.len() as u8, 0];
    good.extend_from_slice(&stored);
    let bad = vec![1, 0, 0x07];
    let mut data = vec![0u8; 16];
    let mut put = |chunks: &[u8]| {
        data.extend_from_slice(chunks);
        (data.len() - chunks.len(), chunks.len())
    };
    let mut entries = vec![
        ("good.txt", 4u8, 5, put(&good)),
        ("bad.txt", 4, 5, put(&bad)),
        ("long.txt", 4, 6, put(&good)),
        ("ghost.txt", 4, 40, put(&[])),
        ("loose.txt", 0, 5, (0, 0)),
    ];
    entries.push(("past.txt", 4, 5, (data.len() - 2, good.len())));

    let (descriptor, table) = (0x20, 0x60);
    let mut header = vec![0u8; table + 0x300];
    let mut u32_at = |at: usize, v: u32| header[at..at + 4].copy_from_slice(&v.to_le_bytes());
    u32_at(0x04, 0x0100_5201);
    u32_at(0x0c, descriptor as u32);
    u32_at(descriptor + 0x0c, (table - descriptor) as u32);
    u32_at(descriptor + 0x1c, 1);
    u32_at(descriptor + 0x28, entries.len() as u32);
    // The one directory, the root, is named by an empty string.
    u32_at(table, 0x1f0);
    for (i, (_, _, expanded, (offset, compressed))) in entries.iter().enumerate() {
        let at = 0x40 + i * 0x30;
        u32_at(table + 4 + i * 4, at as u32);
        u32_at(table + at, (0x200 + i * 0x20) as u32);
        u32_at(table + at + 0x0a, *expanded);
        u32_at(table + at + 0x0e, *compressed as u32);
        u32_at(table + at + 0x26, *offset as u32);
    }
    header[..4].copy_from_slice(b"ISc(");
    for (i, (name, flags, ..)) in entries.iter().enumerate() {
        let at = table + 0x40 + i * 0x30 + 8;
        header[at] = *flags;
        let at = table + 0x200 + i * 0x20;
        header[at..at + name.len()].copy_from_slice(name.as_bytes());
    }
    (header, data)
}

/// An InstallShield 3 archive (`is3.rs`'s layout) of `good.txt`, Adler's
/// imploded `AIAIAIAIAIAIA`; `bad.txt`, whose data says its literals are coded
/// a way the format has not got; and `long.txt`, `good.txt`'s data under a
/// table that says fourteen bytes.
fn imploded() -> Vec<u8> {
    const AIAI: [u8; 8] = [0x00, 0x04, 0x82, 0x24, 0x25, 0x8f, 0x80, 0x7f];
    let mut bytes = vec![0u8; 59];
    bytes[..8].copy_from_slice(&[0x13, 0x5d, 0x65, 0x8c, 0x3a, 0x01, 0x02, 0x00]);
    bytes[12..14].copy_from_slice(&3u16.to_le_bytes());
    bytes[49..51].copy_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&AIAI);
    bytes.extend_from_slice(&[2, 4, 0]);
    let toc = bytes.len() as u32;
    bytes[41..45].copy_from_slice(&toc.to_le_bytes());
    // The root: three files, a six-byte record, no name.
    for field in [3u16, 6, 0] {
        bytes.extend_from_slice(&field.to_le_bytes());
    }
    for (name, expanded, compressed, offset) in [
        ("good.txt", 13u32, 8u32, 59u32),
        ("bad.txt", 1, 3, 67),
        ("long.txt", 14, 8, 59),
    ] {
        let mut record = vec![0u8; 30];
        record[3..7].copy_from_slice(&expanded.to_le_bytes());
        record[7..11].copy_from_slice(&compressed.to_le_bytes());
        record[11..15].copy_from_slice(&offset.to_le_bytes());
        record[23..25].copy_from_slice(&(30 + name.len() as u16).to_le_bytes());
        record[29] = name.len() as u8;
        record.extend_from_slice(name.as_bytes());
        bytes.extend_from_slice(&record);
    }
    bytes
}

/// A cabinet entry (`Source::Packed`, Rock Raiders' and Alpha Team's arm, as a
/// version 5 cabinet) that will not inflate, inflates to a length its header
/// does not give, or runs past its data's end, stops the run naming
/// `DATA1.CAB`, the image, the entry and why; a sound one reads (#169).
#[test]
fn a_cabinet_entry_that_will_not_come_out_is_a_wall() {
    let (header, data) = cabinet();
    let mut tree = Tree::new();
    tree.set_cabinet(&header, "DATA", ROOT)
        .expect("this is a cabinet");
    tree.set_disc(rip("damaged-cabinet.iso", &[("DATA1.CAB", &data)]));

    assert_eq!(
        tree.read(&format!("{ROOT}\\good.txt")),
        Some(b"hello".to_vec())
    );
    assert_eq!(tree.wall(), None, "a sound entry is no wall");
    for (name, why) in [
        ("bad.txt", "block type 3 is not one of the three"),
        ("long.txt", "it unpacks to 5 bytes, and the header says 6"),
        ("ghost.txt", "it unpacks to 0 bytes, and the header says 40"),
        ("past.txt", "past.txt would not read: DATA1.CAB on "),
    ] {
        let wall = wall_after(&mut tree, name);
        assert!(
            wall.contains("DATA1.CAB")
                && wall.contains("damaged-cabinet.iso")
                && wall.contains(name)
                && wall.contains(why),
            "{wall}"
        );
    }
}

/// A cabinet entry whose data file the rip does not have stops the run at
/// the image's own error, which names the image once (#169).
#[test]
fn a_cabinet_entry_whose_data_is_not_on_the_disc_is_a_wall() {
    let (header, _) = cabinet();
    let mut tree = Tree::new();
    tree.set_cabinet(&header, "DATA", ROOT)
        .expect("this is a cabinet");
    tree.set_disc(rip("no-cabinet.iso", &[]));
    let wall = wall_after(&mut tree, "good.txt");
    assert!(
        wall.contains("good.txt would not read out of DATA1.CAB")
            && wall.contains("holds no DATA1.CAB")
            && wall.matches("no-cabinet.iso").count() == 1,
        "{wall}"
    );
}

/// An InstallShield 3 member (`Source::Imploded`, LEGO Chess's arm) that will
/// not explode, or explodes to a size its table does not give, stops the run
/// naming `MAIN.Z`, the member and why; a sound one reads (#169).
#[test]
fn an_imploded_member_that_will_not_come_out_is_a_wall() {
    let mut iso = rip("damaged-archive.iso", &[("MAIN.Z", &imploded())]);
    let mut tree = Tree::new();
    tree.set_expanded(&mut iso, "MAIN.Z", &[], ROOT)
        .expect("this is an archive");
    tree.set_disc(iso);

    assert_eq!(
        tree.read(&format!("{ROOT}\\good.txt")),
        Some(b"AIAIAIAIAIAIA".to_vec())
    );
    assert_eq!(tree.wall(), None, "a sound member is no wall");
    for (name, why) in [
        ("bad.txt", "its first byte is 2"),
        ("long.txt", "it expands to 13 bytes, and the table says 14"),
    ] {
        let wall = wall_after(&mut tree, name);
        assert!(
            wall.contains("MAIN.Z")
                && wall.contains("damaged-archive.iso")
                && wall.contains(name)
                && wall.contains(why),
            "{wall}"
        );
    }
}

/// An ISO-9660 + Joliet image holding `files` inside one Joliet subdirectory
/// `joliet_dir`.
fn rip_subdir_joliet(name: &str, joliet_dir: &str, files: &[(&str, &[u8])]) -> Iso {
    fn ucs2(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_be_bytes).collect()
    }
    let mut image = vec![0u8; (22 + files.len()) * SECTOR];
    // Sector 16: PVD (root at 19), Sector 17: Joliet SVD (root at 20), Sector 18: terminator.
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
    image[19 * SECTOR..19 * SECTOR + pvd_root.len()].copy_from_slice(&pvd_root);

    let jol_root_rec = record(&[0], 20, SECTOR, true);
    image[17 * SECTOR + 156..17 * SECTOR + 156 + jol_root_rec.len()].copy_from_slice(&jol_root_rec);
    let mut jol_root = jol_root_rec;
    jol_root.extend(record(&[1], 20, SECTOR, true));
    jol_root.extend(record(&ucs2(joliet_dir), 21, SECTOR, true));
    image[20 * SECTOR..20 * SECTOR + jol_root.len()].copy_from_slice(&jol_root);

    let mut jol_sub = record(&[0], 21, SECTOR, true);
    jol_sub.extend(record(&[1], 20, SECTOR, true));
    for (n, (file, bytes)) in files.iter().enumerate() {
        let at = 22 + n;
        jol_sub.extend(record(&ucs2(&format!("{file};1")), at, bytes.len(), false));
        image[at * SECTOR..at * SECTOR + bytes.len()].copy_from_slice(bytes);
    }
    image[21 * SECTOR..21 * SECTOR + jol_sub.len()].copy_from_slice(&jol_sub);

    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::write(&path, image).expect("the rip is written");
    Iso::open(&path).expect("the rip opens")
}

/// Cabinets stored in a Joliet subdirectory or at the disc root (`""`) unpack
/// packed entry images, packed tree entries, and loose cabinet-adjacent files
/// cleanly (#427).
#[test]
fn subdirectory_and_root_cabinets_read_entry_images_and_install_trees() {
    let (header, data) = cabinet();
    let files: &[(&str, &[u8])] = &[
        ("DATA1.HDR", &header),
        ("DATA1.CAB", &data),
        ("loose.txt", b"world"),
    ];
    let cases = [
        (
            "Sub Dir",
            true,
            rip_subdir_joliet("subdir-cabinet.iso", "Sub Dir", files),
        ),
        ("", false, rip("root-cabinet.iso", files)),
    ];

    for (dir, joliet, mut iso) in cases {
        let title = Title {
            image: EntryImage {
                path: "good.txt",
                kept: Kept::Cabinet(dir),
                ..Title::STUB.image
            },
            declared: Declared {
                joliet,
                ..Title::STUB.declared
            },
            installed: Installed::Cabinet(dir),
            install_dir: ROOT,
            ..Title::STUB
        };
        if joliet {
            assert!(iso.read_joliet().expect("read joliet"));
        }
        assert_eq!(title.image.read(&mut iso).expect("image reads"), b"hello");

        let mut tree = Tree::new();
        assert_eq!(tree.install(iso, &title).expect("cabinet installs"), 6);
        assert_eq!(
            tree.read(&format!("{ROOT}\\good.txt")),
            Some(b"hello".to_vec())
        );
        assert_eq!(
            tree.read_readonly(&format!("{ROOT}\\good.txt"), joliet),
            Some(b"hello".to_vec())
        );
        assert_eq!(
            tree.read(&format!("{ROOT}\\loose.txt")),
            Some(b"world".to_vec())
        );
        assert_eq!(tree.wall(), None);
    }
}

/// Build a synthetic single-file IS5 cabinet (`header` + compressed payload)
/// with the given version word, directory names, and file entries
/// `(name, dir_idx, flags, payload)` (#446).
fn build_is5_single_cabinet(
    version: u32,
    dirs: &[&str],
    files: &[(&str, u32, u16, Option<&[u8]>)],
) -> Vec<u8> {
    let desc_off: usize = 0x200;
    let ft_off_rel: usize = 0x40;
    let table = desc_off + ft_off_rel;
    let offsets_len = (dirs.len() + files.len()) * 4;
    let descs_rel = offsets_len;
    let strings_rel = descs_rel + files.len() * 0x30;

    let mut strings = Vec::new();
    let mut dir_offs = Vec::with_capacity(dirs.len());
    for d in dirs {
        dir_offs.push(strings_rel + strings.len());
        strings.extend_from_slice(d.as_bytes());
        strings.push(0);
    }
    let mut file_offs = Vec::with_capacity(files.len());
    for (name, ..) in files {
        file_offs.push(strings_rel + strings.len());
        strings.extend_from_slice(name.as_bytes());
        strings.push(0);
    }

    let ft_size = strings_rel + strings.len();
    let data_start = table + ft_size + 16;
    let mut cab = vec![0u8; data_start];
    let put_u32 = |buf: &mut [u8], at: usize, v: u32| {
        buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
    };
    let put_u16 = |buf: &mut [u8], at: usize, v: u16| {
        buf[at..at + 2].copy_from_slice(&v.to_le_bytes());
    };

    cab[..4].copy_from_slice(b"ISc(");
    put_u32(&mut cab, 0x04, version);
    put_u32(&mut cab, 0x0c, desc_off as u32);
    put_u32(&mut cab, 0x10, (ft_off_rel + 0x10) as u32);
    put_u32(&mut cab, 0x14, data_start as u32);
    put_u32(&mut cab, desc_off + 0x0c, ft_off_rel as u32);
    put_u32(&mut cab, desc_off + 0x14, ft_size as u32);
    put_u32(&mut cab, desc_off + 0x1c, dirs.len() as u32);
    put_u32(&mut cab, desc_off + 0x28, files.len() as u32);
    for (i, &off) in dir_offs.iter().enumerate() {
        put_u32(&mut cab, table + i * 4, off as u32);
    }
    cab[table + strings_rel..table + strings_rel + strings.len()].copy_from_slice(&strings);

    for (i, &(_, dir_idx, flags, payload)) in files.iter().enumerate() {
        let entry_rel = descs_rel + i * 0x30;
        put_u32(&mut cab, table + (dirs.len() + i) * 4, entry_rel as u32);
        let at = table + entry_rel;
        put_u32(&mut cab, at, file_offs[i] as u32);
        put_u32(&mut cab, at + 4, dir_idx);
        put_u16(&mut cab, at + 8, flags);
        if let Some(raw) = payload {
            let offset = cab.len() as u32;
            let len = raw.len() as u16;
            let nlen = !len;
            let mut block = Vec::with_capacity(5 + raw.len());
            block.push(1);
            block.extend_from_slice(&len.to_le_bytes());
            block.extend_from_slice(&nlen.to_le_bytes());
            block.extend_from_slice(raw);
            cab.extend_from_slice(&(block.len() as u16).to_le_bytes());
            cab.extend_from_slice(&block);
            let compressed = (cab.len() as u32) - offset;
            put_u32(&mut cab, at + 0x0a, raw.len() as u32);
            put_u32(&mut cab, at + 0x0e, compressed);
            put_u32(&mut cab, at + 0x26, offset);
        }
    }
    cab
}

#[test]
fn read_embedded_header_reads_only_prefix_and_unpacks_entry() {
    let mut cab_bytes = build_is5_single_cabinet(
        0x0100_0004,
        &["", "sub"],
        &[
            ("", 0, 0x0008, None),
            ("payload.bin", 1, 0x0004, Some(b"single-cab-payload")),
        ],
    );
    // Pad with 64 KiB of trailing bulk data to prove only the header prefix is read.
    let header_end = u32::from_le_bytes([
        cab_bytes[0x14],
        cab_bytes[0x15],
        cab_bytes[0x16],
        cab_bytes[0x17],
    ]) as usize;
    cab_bytes.resize(cab_bytes.len() + 65_536, 0xaa);

    let mut iso = rip("embedded-ok.iso", &[("DATA1.CAB", &cab_bytes)]);
    let header =
        Cabinet::read_embedded_header(&mut iso, "DATA1.CAB").expect("embedded header reads");
    assert!(
        header.len() <= header_end,
        "must read only the embedded header prefix ({} <= {header_end}), not full {}",
        header.len(),
        cab_bytes.len()
    );

    let cab = Cabinet::open(&header).expect("embedded header parses");
    assert_eq!(cab.entries().len(), 1);
    let entry = cab.find("payload.bin").expect("entry present");
    let span = iso
        .read_range("DATA1.CAB", entry.offset, entry.compressed as usize)
        .expect("entry span reads");
    assert_eq!(
        cab.unpack(entry, &span).expect("entry unpacks"),
        b"single-cab-payload"
    );
}

#[test]
fn read_embedded_header_refuses_damaged_and_malformed_cabinets() {
    // 1. Not a cabinet
    let mut iso = rip(
        "embedded-not-cab.iso",
        &[("DATA1.CAB", b"NOT_A_CABINET_AT_ALL_0123456789")],
    );
    let err =
        Cabinet::read_embedded_header(&mut iso, "DATA1.CAB").expect_err("non-cabinet refused");
    assert!(
        err.to_string().contains("not an InstallShield cabinet"),
        "{err}"
    );

    // 2. Truncated common header
    let mut iso = rip(
        "embedded-trunc-common.iso",
        &[("DATA1.CAB", b"ISc(\x04\x00\x00\x01")],
    );
    let err = Cabinet::read_embedded_header(&mut iso, "DATA1.CAB")
        .expect_err("truncated common header refused");
    assert!(err.to_string().contains("common header"), "{err}");

    // 3. Unknown version
    let bad_ver = build_is5_single_cabinet(0x0100_700c, &[""], &[]);
    let mut iso = rip("embedded-bad-ver.iso", &[("DATA1.CAB", &bad_ver)]);
    let err = Cabinet::read_embedded_header(&mut iso, "DATA1.CAB").expect_err("version 7 refused");
    assert!(err.to_string().contains("InstallShield 7"), "{err}");

    // 4. Descriptor offset runs past file end
    let mut bad_desc = build_is5_single_cabinet(0x0100_0004, &[""], &[]);
    bad_desc[0x0c..0x10].copy_from_slice(&0x0010_0000u32.to_le_bytes());
    let mut iso = rip("embedded-trunc-desc.iso", &[("DATA1.CAB", &bad_desc)]);
    let err = Cabinet::read_embedded_header(&mut iso, "DATA1.CAB")
        .expect_err("out-of-bounds descriptor refused");
    assert!(err.to_string().contains("descriptor"), "{err}");

    // 5. File-table size runs past file end
    let mut bad_ft = build_is5_single_cabinet(0x0100_0004, &[""], &[]);
    bad_ft[0x200 + 0x14..0x200 + 0x18].copy_from_slice(&0x0010_0000u32.to_le_bytes());
    let mut iso = rip("embedded-trunc-ft.iso", &[("DATA1.CAB", &bad_ft)]);
    let err = Cabinet::read_embedded_header(&mut iso, "DATA1.CAB")
        .expect_err("truncated embedded header refused");
    assert!(err.to_string().contains("embedded header"), "{err}");

    // 6. u32 overflow in desc_off + ft_off_rel + ft_size
    let mut overflow_ft = build_is5_single_cabinet(0x0100_0004, &[""], &[]);
    overflow_ft[0x200 + 0x14..0x200 + 0x18].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut iso = rip("embedded-overflow-ft.iso", &[("DATA1.CAB", &overflow_ft)]);
    let err = Cabinet::read_embedded_header(&mut iso, "DATA1.CAB")
        .expect_err("overflowing embedded header refused");
    assert!(err.to_string().contains("four gigabytes"), "{err}");
}

/// Single-file IS5.0 cabinets (`Kept::SingleCabinet` / `Installed::SingleCabinet`,
/// no `DATA1.HDR`) read entry images and install trees cleanly without letting
/// `FILE_INVALID` empty-name placeholders pollute the declared tree (#446).
#[test]
fn single_file_is50_cabinets_read_entry_images_and_install_trees() {
    let cab = build_is5_single_cabinet(
        0x0100_0004,
        &["", "res", "empty"],
        &[
            ("good.txt", 0, 0x0004, Some(b"hello")),
            ("", 0, 0x0008, None),
            ("", 2, 0x0008, None),
            ("item.dat", 1, 0x0004, Some(b"data")),
        ],
    );
    let files: &[(&str, &[u8])] = &[("DATA1.CAB", &cab)];
    let cases = [
        ("", false, rip("single-root-cab.iso", files)),
        (
            "Sub Dir",
            true,
            rip_subdir_joliet("single-subdir-cab.iso", "Sub Dir", files),
        ),
    ];

    for (dir, joliet, mut iso) in cases {
        let title = Title {
            image: EntryImage {
                path: "good.txt",
                kept: Kept::SingleCabinet(dir),
                ..Title::STUB.image
            },
            declared: Declared {
                joliet,
                ..Title::STUB.declared
            },
            installed: Installed::SingleCabinet(dir),
            install_dir: ROOT,
            ..Title::STUB
        };
        if joliet {
            assert!(iso.read_joliet().expect("read joliet"));
        }
        assert_eq!(title.image.read(&mut iso).expect("image reads"), b"hello");

        let mut tree = Tree::new();
        assert_eq!(
            tree.install(iso, &title).expect("single cabinet installs"),
            2
        );
        assert_eq!(tree.declared_files().len(), 2);
        assert!(
            !tree.holds(ROOT),
            "empty-name placeholder must not register the install root as a file"
        );
        assert_eq!(
            tree.read(&format!("{ROOT}\\good.txt")),
            Some(b"hello".to_vec())
        );
        assert_eq!(
            tree.read(&format!("{ROOT}\\res\\item.dat")),
            Some(b"data".to_vec())
        );
        assert_eq!(
            tree.read_readonly(&format!("{ROOT}\\res\\item.dat"), joliet),
            Some(b"data".to_vec())
        );
        assert_eq!(tree.wall(), None);
    }

    // A damaged single-file cabinet fails cleanly at install and image read.
    let mut bad_iso = rip("single-bad-cab.iso", &[("DATA1.CAB", b"not a cabinet")]);
    let bad_title = Title {
        image: EntryImage {
            path: "good.txt",
            kept: Kept::SingleCabinet(""),
            ..Title::STUB.image
        },
        installed: Installed::SingleCabinet(""),
        install_dir: ROOT,
        ..Title::STUB
    };
    let err = bad_title
        .image
        .read(&mut bad_iso)
        .expect_err("damaged single cabinet image read fails");
    assert!(
        err.to_string().contains("not an InstallShield cabinet"),
        "{err}"
    );
    let mut tree = Tree::new();
    let err = tree
        .install(bad_iso, &bad_title)
        .expect_err("damaged single cabinet install fails");
    assert!(
        err.to_string().contains("not an InstallShield cabinet"),
        "{err}"
    );
}

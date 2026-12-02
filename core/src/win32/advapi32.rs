//! The registry.
//!
//! A declared value in the shape of a tree: the keys a title reads are the
//! ones its installer would have written, and what the guest writes back is
//! kept for the rest of the run and persisted as deterministic overrides in the
//! run's profile directory (`registry.llreg`, #450). Nothing here reaches the
//! host's own registry, because there isn't one, and a run must not depend on
//! the machine it was taken on.

use std::collections::BTreeMap;
use std::path::Path;

use super::{stdcall, Ctx, Shim, State};
use crate::cpu::Stop;
use crate::guest::GuestMem;

pub const SHIMS: &[Shim] = &[
    stdcall("ADVAPI32", "RegCreateKeyA", 3, reg_create_key),
    stdcall("ADVAPI32", "RegCreateKeyExA", 9, reg_create_key_ex),
    stdcall("ADVAPI32", "RegOpenKeyA", 3, reg_open_key),
    stdcall("ADVAPI32", "RegOpenKeyExA", 5, reg_open_key_ex),
    stdcall("ADVAPI32", "RegQueryValueExA", 6, reg_query_value_ex),
    stdcall("ADVAPI32", "RegSetValueExA", 6, reg_set_value_ex),
    stdcall("ADVAPI32", "RegCloseKey", 1, reg_close_key),
];

/// File inside a title's profile directory where guest-written registry
/// overrides are persisted across cold restarts (#450).
pub const REGISTRY_FILE: &str = "registry.llreg";

const REGISTRY_MAGIC: &[u8; 8] = b"LLREG\0\x01\0";

/// Guest-mutated registry overrides: folded key path -> folded value name ->
/// `Some((kind, bytes))` for a written value or `None` for a deletion.
pub type RegistryOverrides = BTreeMap<String, BTreeMap<String, Option<(u32, Vec<u8>)>>>;

/// What the registry answers with.
const ERROR_SUCCESS: u32 = 0;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_MORE_DATA: u32 = 234;

/// The value kinds a title on this roster stores.
pub const REG_SZ: u32 = 1;

/// Encode guest registry overrides into a canonical, deterministic `LLREG v1`
/// binary blob.
#[must_use]
pub fn encode_registry_overrides(overrides: &RegistryOverrides) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(REGISTRY_MAGIC);
    let key_count = u32::try_from(overrides.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&key_count.to_le_bytes());
    for (key, values) in overrides {
        let key_bytes = key.as_bytes();
        out.extend_from_slice(&u32::try_from(key_bytes.len()).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(key_bytes);
        out.extend_from_slice(&u32::try_from(values.len()).unwrap_or(0).to_le_bytes());
        for (name, entry) in values {
            let name_bytes = name.as_bytes();
            out.extend_from_slice(&u32::try_from(name_bytes.len()).unwrap_or(0).to_le_bytes());
            out.extend_from_slice(name_bytes);
            match entry {
                Some((kind, data)) => {
                    out.push(1);
                    out.extend_from_slice(&kind.to_le_bytes());
                    out.extend_from_slice(&u32::try_from(data.len()).unwrap_or(0).to_le_bytes());
                    out.extend_from_slice(data);
                }
                None => {
                    out.push(0);
                }
            }
        }
    }
    out
}

/// Decode an `LLREG v1` binary blob produced by [`encode_registry_overrides`].
///
/// # Errors
/// When the bytes have an invalid magic header, are truncated, contain invalid
/// UTF-8 or tags, or carry trailing bytes.
pub fn decode_registry_overrides(bytes: &[u8]) -> Result<RegistryOverrides, String> {
    if bytes.get(..REGISTRY_MAGIC.len()) != Some(REGISTRY_MAGIC.as_slice()) {
        return Err("invalid registry persistence magic".to_owned());
    }
    let mut at = REGISTRY_MAGIC.len();
    let read_bytes = |at: &mut usize, len: usize, what: &str| -> Result<&[u8], String> {
        let end = at
            .checked_add(len)
            .ok_or_else(|| format!("overflow in registry {what}"))?;
        let slice = bytes
            .get(*at..end)
            .ok_or_else(|| format!("truncated registry {what}"))?;
        *at = end;
        Ok(slice)
    };
    let read_u32 = |at: &mut usize, what: &str| -> Result<u32, String> {
        let slice = read_bytes(at, 4, what)?;
        Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    };
    let read_string = |at: &mut usize, what: &str| -> Result<String, String> {
        let len = read_u32(at, what)? as usize;
        let slice = read_bytes(at, len, what)?;
        std::str::from_utf8(slice)
            .map(str::to_owned)
            .map_err(|_| format!("invalid UTF-8 in registry {what}"))
    };

    let key_count = read_u32(&mut at, "key count")? as usize;
    let mut out = RegistryOverrides::new();
    for _ in 0..key_count {
        let key = read_string(&mut at, "key path")?;
        let val_count = read_u32(&mut at, "value count")? as usize;
        let mut values = BTreeMap::new();
        for _ in 0..val_count {
            let name = read_string(&mut at, "value name")?;
            let tag = *bytes
                .get(at)
                .ok_or_else(|| "truncated registry value tag".to_owned())?;
            at += 1;
            let entry = match tag {
                0 => None,
                1 => {
                    let kind = read_u32(&mut at, "value kind")?;
                    let len = read_u32(&mut at, "value length")? as usize;
                    let data = read_bytes(&mut at, len, "value bytes")?.to_vec();
                    Some((kind, data))
                }
                other => return Err(format!("unknown registry value tag {other}")),
            };
            values.insert(name, entry);
        }
        out.insert(key, values);
    }
    if at != bytes.len() {
        return Err(format!(
            "trailing {} bytes in registry persistence file",
            bytes.len() - at
        ));
    }
    Ok(out)
}

/// Persist guest registry overrides into `<profile_dir>/registry.llreg`.
///
/// # Errors
/// When the profile directory cannot be created or the file cannot be written.
pub fn save_registry_overrides(
    profile_dir: &Path,
    overrides: &RegistryOverrides,
) -> std::io::Result<()> {
    std::fs::create_dir_all(profile_dir)?;
    let encoded = encode_registry_overrides(overrides);
    let target = profile_dir.join(REGISTRY_FILE);
    let tmp = profile_dir.join("registry.llreg.tmp");
    if let Err(err) = std::fs::write(&tmp, &encoded) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Load persisted guest registry overrides from `<profile_dir>/registry.llreg`
/// if the file exists. Returns `Ok(None)` without touching disk when absent.
///
/// # Errors
/// When the file exists but cannot be read or decoded.
pub fn load_registry_overrides(profile_dir: &Path) -> Result<Option<RegistryOverrides>, String> {
    let path = profile_dir.join(REGISTRY_FILE);
    if !path.is_file() {
        return Ok(None);
    }
    let bytes =
        std::fs::read(&path).map_err(|e| format!("could not read {}: {e}", path.display()))?;
    decode_registry_overrides(&bytes).map(Some)
}

/// Where a key sits, spelled the way the guest asked for it.
fn key_path(state: &State, root: u32, name: &str) -> String {
    let sub = name.trim_matches('\\');
    let base = match root {
        0x8000_0000 => "HKCR".to_owned(),
        0x8000_0001 => "HKCU".to_owned(),
        0x8000_0002 => "HKLM".to_owned(),
        0x8000_0003 => "HKU".to_owned(),
        handle => state.key_of(handle).unwrap_or_else(|| "HK?".to_owned()),
    };
    if sub.is_empty() {
        base
    } else {
        format!("{base}\\{sub}")
    }
}

fn reg_create_key(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    let name = ctx.string(args[1]).map_err(Stop::Fault)?;
    let path = key_path(ctx.state, args[0], &name);
    let handle = ctx.state.open_key(&path);
    ctx.mem.write_u32(args[2], handle).map_err(Stop::Fault)?;
    Ok(ERROR_SUCCESS)
}

fn reg_create_key_ex(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    let name = ctx.string(args[1]).map_err(Stop::Fault)?;
    let path = key_path(ctx.state, args[0], &name);
    let existed = ctx.state.registry_has(&path);
    let handle = ctx.state.open_key(&path);
    ctx.mem.write_u32(args[7], handle).map_err(Stop::Fault)?;
    if args[8] != 0 {
        // REG_CREATED_NEW_KEY is 1 and REG_OPENED_EXISTING_KEY is 2.
        ctx.mem
            .write_u32(args[8], if existed { 2 } else { 1 })
            .map_err(Stop::Fault)?;
    }
    Ok(ERROR_SUCCESS)
}

fn reg_open_key(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // RegOpenKeyA(hKey, lpSubKey, phkResult): legacy 3-arg form of RegOpenKeyExA.
    reg_open_key_ex(ctx, &[args[0], args[1], 0, 0, args[2]])
}

fn reg_open_key_ex(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    let name = ctx.string(args[1]).map_err(Stop::Fault)?;
    let path = key_path(ctx.state, args[0], &name);
    if !ctx.state.registry_has(&path) {
        return Ok(ERROR_FILE_NOT_FOUND);
    }
    let handle = ctx.state.open_key(&path);
    ctx.mem.write_u32(args[4], handle).map_err(Stop::Fault)?;
    Ok(ERROR_SUCCESS)
}

fn reg_query_value_ex(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    let (key, name_at, kind_at, data_at, size_at) = (args[0], args[1], args[3], args[4], args[5]);
    let name = ctx.string(name_at).map_err(Stop::Fault)?;
    let Some(path) = ctx.state.key_of(key) else {
        return Ok(ERROR_FILE_NOT_FOUND);
    };
    let Some((kind, bytes)) = ctx.state.registry_value(&path, &name) else {
        // Recorded the way a missing file is: what a title reads is how the
        // declared machine learns what its installer would have written, and
        // a title reading a value nobody wrote carries on with whatever was
        // in the buffer it asked us to fill.
        ctx.log
            .line(&format!("registry value missing {path}\\{name}"));
        return Ok(ERROR_FILE_NOT_FOUND);
    };
    let needed = u32::try_from(bytes.len()).unwrap_or(0);
    if kind_at != 0 {
        ctx.mem.write_u32(kind_at, kind).map_err(Stop::Fault)?;
    }
    let room = if size_at == 0 {
        0
    } else {
        ctx.mem.read_u32(size_at).map_err(Stop::Fault)?
    };
    let fits = room >= needed;
    if data_at != 0 && fits {
        ctx.mem.write(data_at, &bytes).map_err(Stop::Fault)?;
    }
    if size_at != 0 {
        ctx.mem.write_u32(size_at, needed).map_err(Stop::Fault)?;
    }
    // No buffer at all asks how big the value is; one too small for it is
    // told so, with the size it needs written, as Windows does.
    Ok(if data_at != 0 && !fits {
        ERROR_MORE_DATA
    } else {
        ERROR_SUCCESS
    })
}

fn reg_set_value_ex(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    let (key, name_at, kind, data_at, len) = (args[0], args[1], args[3], args[4], args[5]);
    let name = ctx.string(name_at).map_err(Stop::Fault)?;
    let Some(path) = ctx.state.key_of(key) else {
        return Ok(ERROR_FILE_NOT_FOUND);
    };
    let bytes = if len == 0 {
        Vec::new()
    } else {
        ctx.mem
            .slice(data_at, len as usize)
            .map_err(Stop::Fault)?
            .to_vec()
    };
    ctx.state.set_registry_value(&path, &name, kind, bytes);
    if let Some(profile_dir) = ctx.tree.profile_dir() {
        if let Err(err) = save_registry_overrides(profile_dir, ctx.state.registry_overrides()) {
            ctx.state.saves_refused += 1;
            ctx.log.line(&format!("registry save refused: {err}"));
        }
    }
    Ok(ERROR_SUCCESS)
}

fn reg_close_key(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    ctx.state.close(args[0]);
    Ok(ERROR_SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::{
        decode_registry_overrides, encode_registry_overrides, load_registry_overrides,
        reg_close_key, reg_create_key_ex, reg_open_key, reg_query_value_ex, reg_set_value_ex,
        ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, REGISTRY_FILE, REG_SZ,
    };
    use crate::guest::GuestMem;
    use crate::win32::tests::with_test_ctx;
    use std::path::PathBuf;

    fn temp_profile(tag: &str) -> PathBuf {
        let base = std::env::var_os("CARGO_TARGET_TMPDIR")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("CARGO_TARGET_DIR").map(|d| PathBuf::from(d).join("tmp")))
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!("advapi32-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp profile dir");
        dir
    }

    #[test]
    fn reg_open_key_opens_seeded_key_and_refuses_missing() {
        with_test_ctx(crate::guest::heap::HEAP_BASE as usize + 0x10_0000, |ctx| {
            let sub_at = 0x1000u32;
            let out_at = 0x1100u32;
            ctx.mem.write(sub_at, b"Software\\Test\\Key\0").unwrap();

            assert_eq!(
                reg_open_key(ctx, &[0x8000_0002, sub_at, out_at]).unwrap(),
                ERROR_FILE_NOT_FOUND
            );

            ctx.state.declare_registry(
                "HKLM\\Software\\Test\\Key",
                "Val",
                REG_SZ,
                b"ok\0".to_vec(),
            );
            assert_eq!(
                reg_open_key(ctx, &[0x8000_0002, sub_at, out_at]).unwrap(),
                ERROR_SUCCESS
            );
            let handle = ctx.mem.read_u32(out_at).unwrap();
            assert_eq!(
                ctx.state.key_of(handle).as_deref(),
                Some("HKLM\\Software\\Test\\Key")
            );
            assert_eq!(reg_close_key(ctx, &[handle]).unwrap(), ERROR_SUCCESS);
        });
    }

    #[test]
    fn registry_overrides_persist_only_on_guest_mutation_and_reload_cleanly() {
        let profile = temp_profile("persist");
        with_test_ctx(crate::guest::heap::HEAP_BASE as usize + 0x10_0000, |ctx| {
            ctx.tree.set_profile(profile.clone());
            ctx.state.declare_registry(
                r"HKLM\Software\Example\Game",
                "InstallDir",
                REG_SZ,
                b"C:\\Game\0".to_vec(),
            );
            assert!(
                !profile.join(REGISTRY_FILE).exists(),
                "declared defaults alone must not create registry.llreg"
            );

            let key_at = 0x1000u32;
            let val_name_at = 0x1100u32;
            let val_data_at = 0x1200u32;
            let hkey_at = 0x1300u32;
            ctx.mem.write(key_at, b"Software\\Example\\Game\0").unwrap();
            ctx.mem.write(val_name_at, b"Progress\0").unwrap();
            ctx.mem.write(val_data_at, b"2\0").unwrap();

            assert_eq!(
                reg_create_key_ex(ctx, &[0x8000_0002, key_at, 0, 0, 0, 0, 0, hkey_at, 0]).unwrap(),
                ERROR_SUCCESS
            );
            let handle = ctx.mem.read_u32(hkey_at).unwrap();
            assert_eq!(
                reg_set_value_ex(ctx, &[handle, val_name_at, 0, REG_SZ, val_data_at, 2]).unwrap(),
                ERROR_SUCCESS
            );
            assert_eq!(reg_close_key(ctx, &[handle]).unwrap(), ERROR_SUCCESS);
            assert!(
                profile.join(REGISTRY_FILE).is_file(),
                "guest RegSetValueExA must write registry.llreg"
            );
        });

        // Cold restart on the same profile reloads guest overrides on top of
        // fresh installer-declared defaults.
        let loaded = load_registry_overrides(&profile)
            .expect("decode persisted registry")
            .expect("registry.llreg present");
        let reencoded = encode_registry_overrides(&loaded);
        assert_eq!(
            decode_registry_overrides(&reencoded).expect("round-trip decode"),
            loaded
        );

        with_test_ctx(crate::guest::heap::HEAP_BASE as usize + 0x10_0000, |ctx| {
            ctx.state.declare_registry(
                r"HKLM\Software\Example\Game",
                "InstallDir",
                REG_SZ,
                b"C:\\Game\0".to_vec(),
            );
            assert_eq!(ctx.state.apply_registry_overrides(loaded), 1);

            let key_at = 0x1000u32;
            let name_at = 0x1100u32;
            let kind_at = 0x1200u32;
            let out_at = 0x1300u32;
            let size_at = 0x1400u32;
            let hkey_at = 0x1500u32;
            ctx.mem.write(key_at, b"Software\\Example\\Game\0").unwrap();
            ctx.mem.write(name_at, b"Progress\0").unwrap();
            ctx.mem.write_u32(size_at, 32).unwrap();

            assert_eq!(
                reg_open_key(ctx, &[0x8000_0002, key_at, hkey_at]).unwrap(),
                ERROR_SUCCESS
            );
            let handle = ctx.mem.read_u32(hkey_at).unwrap();
            assert_eq!(
                reg_query_value_ex(ctx, &[handle, name_at, 0, kind_at, out_at, size_at]).unwrap(),
                ERROR_SUCCESS
            );
            assert_eq!(ctx.mem.read_u32(kind_at).unwrap(), REG_SZ);
            assert_eq!(ctx.mem.read_u32(size_at).unwrap(), 2);
            assert_eq!(ctx.mem.slice(out_at, 2).unwrap(), b"2\0");
            assert_eq!(
                ctx.state
                    .registry_value(r"HKLM\Software\Example\Game", "InstallDir"),
                Some((REG_SZ, b"C:\\Game\0".to_vec())),
                "untouched declared defaults stay intact"
            );
        });

        let _ = std::fs::remove_dir_all(&profile);
    }

    #[test]
    fn declare_registry_does_not_clobber_loaded_override() {
        with_test_ctx(crate::guest::heap::HEAP_BASE as usize + 0x10_0000, |ctx| {
            let mut overrides = super::RegistryOverrides::new();
            overrides
                .entry(r"HKLM\SOFTWARE\EXAMPLE\GAME".to_owned())
                .or_default()
                .insert("PROGRESS".to_owned(), Some((REG_SZ, b"5\0".to_vec())));
            assert_eq!(ctx.state.apply_registry_overrides(overrides), 1);

            ctx.state.declare_registry(
                r"HKLM\Software\Example\Game",
                "Progress",
                REG_SZ,
                b"0\0".to_vec(),
            );
            assert_eq!(
                ctx.state
                    .registry_value(r"HKLM\Software\Example\Game", "Progress"),
                Some((REG_SZ, b"5\0".to_vec()))
            );
        });
    }

    #[test]
    fn decode_registry_overrides_rejects_bad_magic_and_truncation() {
        assert!(decode_registry_overrides(b"NOPE").is_err());
        assert!(decode_registry_overrides(b"LLREG\0\x01\0\x01").is_err());
        assert!(decode_registry_overrides(b"LLREG\0\x01\0\x00\x00\x00\x00extra").is_err());

        // u32::MAX key-string length must fail cleanly without huge allocation.
        let mut huge_key_len = Vec::from(b"LLREG\0\x01\0".as_slice());
        huge_key_len.extend_from_slice(&1u32.to_le_bytes());
        huge_key_len.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_registry_overrides(&huge_key_len).is_err());

        // u32::MAX value-bytes length must fail cleanly without huge allocation.
        let mut huge_val_len = Vec::from(b"LLREG\0\x01\0".as_slice());
        huge_val_len.extend_from_slice(&1u32.to_le_bytes());
        huge_val_len.extend_from_slice(&1u32.to_le_bytes());
        huge_val_len.push(b'K');
        huge_val_len.extend_from_slice(&1u32.to_le_bytes());
        huge_val_len.extend_from_slice(&1u32.to_le_bytes());
        huge_val_len.push(b'V');
        huge_val_len.push(1);
        huge_val_len.extend_from_slice(&REG_SZ.to_le_bytes());
        huge_val_len.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_registry_overrides(&huge_val_len).is_err());

        // Unknown value tag (2).
        let mut bad_tag = Vec::from(b"LLREG\0\x01\0".as_slice());
        bad_tag.extend_from_slice(&1u32.to_le_bytes());
        bad_tag.extend_from_slice(&1u32.to_le_bytes());
        bad_tag.push(b'K');
        bad_tag.extend_from_slice(&1u32.to_le_bytes());
        bad_tag.extend_from_slice(&1u32.to_le_bytes());
        bad_tag.push(b'V');
        bad_tag.push(2);
        let err = decode_registry_overrides(&bad_tag).unwrap_err();
        assert!(err.contains("unknown registry value tag 2"), "{err}");

        // Invalid UTF-8 in key path.
        let mut bad_utf8 = Vec::from(b"LLREG\0\x01\0".as_slice());
        bad_utf8.extend_from_slice(&1u32.to_le_bytes());
        bad_utf8.extend_from_slice(&2u32.to_le_bytes());
        bad_utf8.extend_from_slice(&[0xff, 0xfe]);
        let err = decode_registry_overrides(&bad_utf8).unwrap_err();
        assert!(err.contains("invalid UTF-8"), "{err}");
    }
}

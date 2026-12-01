//! DirectX Setup redistributable (`dsetup.dll`, ADR-0002, #447).
//!
//! Titles probing for DirectX 7 dynamically load `dsetup.dll` and query
//! `DirectXSetupGetVersion`. Answering from core keeps Microsoft's
//! redistributable out of guest execution and matches the declared DirectX 7.0
//! version (`4.07.00.0700`, `0x00040007` / `0x000002BC`).

use super::{stdcall, Ctx, Shim};
use crate::cpu::Stop;
use crate::guest::GuestMem;

pub const SHIMS: &[Shim] = &[stdcall(
    "DSETUP",
    "DirectXSetupGetVersion",
    2,
    directx_setup_get_version,
)];

/// DirectX 7.0 major/minor (`4.07`) and revision (`700 = 0x2BC`), matching
/// `version.rs`.
const DX7_VERSION: u32 = 0x0004_0007;
const DX7_REVISION: u32 = 0x0000_02bc;

/// `INT WINAPI DirectXSetupGetVersion(DWORD *lpdwVersion, DWORD *lpdwRevision)`.
fn directx_setup_get_version(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    if args[0] != 0 {
        ctx.mem
            .write_u32(args[0], DX7_VERSION)
            .map_err(Stop::Fault)?;
    }
    if args[1] != 0 {
        ctx.mem
            .write_u32(args[1], DX7_REVISION)
            .map_err(Stop::Fault)?;
    }
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guest::GuestMem;
    use crate::win32::tests::with_test_ctx;

    #[test]
    fn directx_setup_get_version_writes_dx7_and_handles_null_pointers() {
        with_test_ctx(crate::machine::ARENA_BYTES, |ctx| {
            let ver_ptr = ctx.state.heap.alloc(8);
            let rev_ptr = ver_ptr + 4;

            let ret = directx_setup_get_version(ctx, &[ver_ptr, rev_ptr]).unwrap();
            assert_eq!(ret, 1);
            assert_eq!(ctx.mem.read_u32(ver_ptr).unwrap(), 0x0004_0007);
            assert_eq!(ctx.mem.read_u32(rev_ptr).unwrap(), 0x0000_02bc);

            let ret_null = directx_setup_get_version(ctx, &[0, 0]).unwrap();
            assert_eq!(ret_null, 1);
        });
    }
}

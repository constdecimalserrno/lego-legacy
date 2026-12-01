//! Windows Print Spooler (`WINSPOOL.DRV`, ADR-0002, #447).
//!
//! The declared machine has no attached printers.

use super::{stdcall, Ctx, Shim};
use crate::cpu::Stop;
use crate::guest::GuestMem;

pub const SHIMS: &[Shim] = &[stdcall("WINSPOOL", "EnumPrintersA", 7, enum_printers)];

/// `BOOL WINAPI EnumPrintersA(DWORD Flags, LPSTR Name, DWORD Level, LPBYTE pPrinterEnum, DWORD cbBuf, LPDWORD pcbNeeded, LPDWORD pcReturned)`.
///
/// The declared machine has no printers: write zero for `pcbNeeded` and
/// `pcReturned` and return `0` (`FALSE`).
fn enum_printers(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    let (pcb_needed, pc_returned) = (args[5], args[6]);
    if pcb_needed != 0 {
        ctx.mem.write_u32(pcb_needed, 0).map_err(Stop::Fault)?;
    }
    if pc_returned != 0 {
        ctx.mem.write_u32(pc_returned, 0).map_err(Stop::Fault)?;
    }
    ctx.state.last_error = 0;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guest::GuestMem;
    use crate::win32::tests::with_test_ctx;

    #[test]
    fn enum_printers_reports_zero_printers() {
        with_test_ctx(crate::machine::ARENA_BYTES, |ctx| {
            let needed = ctx.state.heap.alloc(8);
            let returned = needed + 4;
            ctx.mem.write_u32(needed, 99).unwrap();
            ctx.mem.write_u32(returned, 99).unwrap();
            assert_eq!(
                enum_printers(ctx, &[0, 0, 2, 0, 0, needed, returned]).unwrap(),
                0
            );
            assert_eq!(ctx.mem.read_u32(needed).unwrap(), 0);
            assert_eq!(ctx.mem.read_u32(returned).unwrap(), 0);
        });
    }
}

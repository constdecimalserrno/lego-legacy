//! Multiple Provider Router (`MPR.dll`, ADR-0002, #447).
//!
//! The declared machine has only local fixed and CD-ROM drives, never mapped
//! network shares.

use super::{stdcall, Ctx, Shim};
use crate::cpu::Stop;

pub const SHIMS: &[Shim] = &[stdcall("MPR", "WNetGetConnectionA", 3, wnet_get_connection)];

/// `ERROR_NOT_CONNECTED` (`winerror.h`): the local device is not a network
/// redirection.
const ERROR_NOT_CONNECTED: u32 = 2250;

/// `DWORD WINAPI WNetGetConnectionA(LPCSTR lpLocalName, LPSTR lpRemoteName, LPDWORD lpnLength)`.
fn wnet_get_connection(_ctx: &mut Ctx<'_>, _args: &[u32]) -> Result<u32, Stop> {
    Ok(ERROR_NOT_CONNECTED)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win32::tests::with_test_ctx;

    #[test]
    fn wnet_get_connection_reports_not_connected() {
        with_test_ctx(0x10_0000, |ctx| {
            assert_eq!(wnet_get_connection(ctx, &[0, 0, 0]).unwrap(), 2250);
        });
    }
}

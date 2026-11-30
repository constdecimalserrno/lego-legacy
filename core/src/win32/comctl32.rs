//! COMCTL32: Windows Common Controls initialization.

use super::{stdcall, Ctx, Shim};
use crate::cpu::Stop;

pub const SHIMS: &[Shim] = &[
    // Ordinal #17 in Windows 9x/NT `comctl32.dll` is `InitCommonControls()`.
    stdcall("COMCTL32", "#17", 0, init_common_controls),
    stdcall("COMCTL32", "InitCommonControls", 0, init_common_controls),
];

fn init_common_controls(_ctx: &mut Ctx<'_>, _args: &[u32]) -> Result<u32, Stop> {
    Ok(0)
}

#[cfg(test)]
mod tests {
    use crate::win32::tests::with_test_ctx;

    #[test]
    fn init_common_controls_resolves_by_ordinal_17_and_name() {
        let ord = crate::win32::find("COMCTL32", "#17").expect("COMCTL32!#17");
        let named =
            crate::win32::find("COMCTL32", "InitCommonControls").expect("InitCommonControls");
        assert_eq!(ord.args, 0);
        assert_eq!(named.args, 0);
        with_test_ctx(crate::guest::heap::HEAP_BASE as usize + 0x1_0000, |ctx| {
            assert_eq!((ord.run)(ctx, &[]).unwrap(), 0);
            assert_eq!((named.run)(ctx, &[]).unwrap(), 0);
        });
    }
}

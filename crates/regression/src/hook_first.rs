//! The "hooked" scenario's stand-in for another mod, inside the test DLL. It used to be a DLL of its
//! own, `ds2_hookfirst.dll`, but Windows Smart App Control refused to load that unsigned DLL while it
//! let this one through, so the scenario never ran. The runner lists this DLL first in the load order
//! for the scenario and sets `hook_first=true`.
//!
//! From `DllMain`, before either mod starts, it hooks the start of every game function either mod
//! hooks, with MinHook, the way another mod would. Each hook passes straight through, so the game
//! behaves the same, but the first bytes of each function are now a jump. That's what made players'
//! logs say "signature ... matched 0 times".
//!
//! Once a save is loaded, it also swaps the game's item table for a copy without the mods' rows, as a
//! mod that edits items might, so the test checks both mods put their rows back. It writes to its own
//! log, `ds2_hookfirst.log`, which the runner checks.

use ds2::game::{self, SIGNATURES};
use ds2::scan;
use minhook::MinHook;
use std::ffi::c_void;
use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;

/// Room for each pass-through detour: `jmp [rip+0]` and the address it jumps to, 14 bytes.
const THUNK_STRIDE: usize = 16;

#[link(name = "kernel32")]
extern "system" {
    fn VirtualAlloc(address: *mut c_void, size: usize, kind: u32, protect: u32) -> *mut u8;
}
const MEM_COMMIT_RESERVE: u32 = 0x3000;
const PAGE_EXECUTE_READWRITE: u32 = 0x40;

/// The two mods' item rows, to say whether the stock copy really lacks them.
const MOD_ITEMS: [(u32, &str); 2] = [(60_355_010, "Pocket Bonfire"), (60_595_010, "Easy Go")];

fn read_param(addr: usize) -> Option<Vec<u8>> {
    ds2::param::read_with(|at, len| ds2::mem::read_bytes(addr + at, len)).ok()
}

/// Does what another mod that edits items might: keeps a copy of the item table the game first made,
/// and once a save is loaded and the mods have added their rows, points the game at that copy, which
/// lacks them. Both mods have to notice and add their rows again, or their items lose their names and
/// stop working. The copy has a name on every row, the way param editors save them (SebasLv100's Easy
/// Mode is one), which 0.12.0 refused.
fn swap_item_table() {
    use std::time::{Duration, Instant};
    let Ok(module) = game::game_module() else { return };
    let Ok(addrs) = game::resolve(&module) else {
        note("item table swap: the game's addresses weren't found".into());
        return;
    };
    let started = Instant::now();
    let stock = loop {
        if let Some(bytes) = addrs.item_param().and_then(read_param) {
            break bytes;
        }
        if started.elapsed() > Duration::from_secs(180) {
            note("item table swap: the game never loaded its item table".into());
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let (rows, stock): (Vec<&str>, Vec<u8>) = match ds2::param::Param::parse_rows(&stock) {
        Ok(mut p) => {
            let rows = MOD_ITEMS.iter().filter(|(id, _)| p.row(*id).is_some()).map(|(_, n)| *n).collect();
            p.name_every_row();
            (rows, p.to_bytes().unwrap_or(stock))
        }
        Err(_) => (vec!["unreadable"], stock),
    };
    note(format!(
        "item table copied as the game made it and every row named, {} bytes, with the mods' rows: {}",
        stock.len(),
        if rows.is_empty() { "none".into() } else { rows.join(", ") }
    ));
    while !addrs.playable() {
        if started.elapsed() > Duration::from_secs(600) {
            note("item table swap: no save was loaded".into());
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_secs(1));
    let copy: &'static mut [u8] = Vec::leak(stock);
    let swapped = addrs.set_item_param(copy.as_ptr() as usize);
    note(format!("swapped the item table for the copy without the mods' rows: {swapped}"));
}

unsafe fn hook_everything() -> String {
    let module = match game::game_module() {
        Ok(m) => m,
        Err(e) => return format!("nothing hooked: {e}"),
    };
    let mut targets: Vec<(&str, &str)> = SIGNATURES.iter().filter(|s| s.start).map(|s| (s.name, s.aob)).collect();
    targets.push(("QuitToTitle", crate::AOB_QUIT_TO_TITLE));

    let thunks = VirtualAlloc(std::ptr::null_mut(), 4096, MEM_COMMIT_RESERVE, PAGE_EXECUTE_READWRITE);
    if thunks.is_null() {
        return "nothing hooked: no memory for the detours".into();
    }
    let mut hooked = Vec::new();
    for (i, (name, aob)) in targets.iter().enumerate() {
        let Ok(target) = scan::find_function(&module, aob) else {
            note(format!("{name}: not found, not hooked"));
            continue;
        };
        let thunk = thunks.add(i * THUNK_STRIDE);
        // jmp [rip+0]; the address is filled in once MinHook has made the trampoline.
        std::ptr::copy_nonoverlapping([0xFFu8, 0x25, 0, 0, 0, 0].as_ptr(), thunk, 6);
        match MinHook::create_hook(target as *mut c_void, thunk as *mut c_void) {
            Ok(trampoline) => {
                std::ptr::write_unaligned(thunk.add(6) as *mut usize, trampoline as usize);
                hooked.push(format!("{name} at +{:#x}", target - module.base));
            }
            Err(e) => note(format!("{name}: hook failed: {e:?}")),
        }
    }
    match MinHook::enable_all_hooks() {
        Ok(()) => format!("hooked {} functions first: {}", hooked.len(), hooked.join(", ")),
        Err(e) => format!("hooks created but not enabled: {e:?}"),
    }
}

static LOG: OnceLock<PathBuf> = OnceLock::new();

/// One line in `ds2_hookfirst.log`. The test's own log isn't open yet when `DllMain` hooks.
fn note(line: String) {
    let Some(path) = LOG.get() else { return };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}

/// Hooks everything and starts the item table swap. Call from `DllMain`, with the DLL's folder.
pub fn start(dir: &std::path::Path) {
    let _ = LOG.set(dir.join("ds2_hookfirst.log"));
    note(format!("---- ds2_hookfirst.log (ds2 {}) opened", env!("CARGO_PKG_VERSION")));
    let summary = ds2::hooks::serialized(|| unsafe { hook_everything() });
    note(summary);
    std::thread::spawn(swap_item_table);
}

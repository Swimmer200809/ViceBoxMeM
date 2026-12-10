// ViceBox - Lightweight Launcher & 16GB Low-RAM Optimizer
// Copyright (C) 2026 @Swimmer
// Licensed under the GNU General Public License v3.0 (GPL-3.0)
//
// A classic Win32 launcher for the VIctory compatibility layer.
//
// No GUI framework: every control is the system's own BUTTON / STATIC class created with
// CreateWindowExW, and the executable ships without a common-controls v6 manifest, so Windows
// draws it in its pre-visual-styles look (Windows 95/2000 style grey, sunken edges).
//
// What it does:
//   - self-check: physical RAM (GlobalMemoryStatusEx) and the commit limit, plus the card and
//     the processor, both read from the registry; warns when the machine is one of those 16 GB
//     laptops the engine needs a bigger page file for;
//   - picks the game folder, writes victory.toml next to the engine;
//   - starts engine\victory-release.exe or engine\victory-diag.exe with the measured "16 GB
//     gaming laptop" preset (Series S, 12 GB card budgets, 24-core thread counts);
//   - maintenance: shader translation (`shaders`), pipeline warm-up (`warm --used`), a copy of
//     the save folder, and a one-shot EmptyWorkingSet sweep of idle processes before the game
//     starts (never afterwards).

#![windows_subsystem = "windows"]

use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard, OnceLock};

use windows_sys::Win32::Foundation::{
    CloseHandle, FreeLibrary, GetLastError, HWND, INVALID_HANDLE_VALUE, LPARAM, LRESULT, RECT,
    SYSTEMTIME, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    CreateFontW, CreateSolidBrush, DrawEdge, DrawTextW, FillRect, GetDC, InvalidateRect, ReleaseDC,
    SetBkMode, SetTextColor, UpdateWindow, BF_ADJUST, BF_RECT, DT_CALCRECT, DT_CENTER, DT_LEFT,
    DT_SINGLELINE, DT_TOP, DT_VCENTER, EDGE_RAISED, EDGE_SUNKEN, HDC, TRANSPARENT,
};
use windows_sys::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Environment::{SetEnvironmentVariableW};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::ProcessStatus::{EmptyWorkingSet, EnumProcesses};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ,
};
use windows_sys::Win32::System::SystemInformation::{
    GetLocalTime, GetLogicalProcessorInformation, GetSystemInfo, GlobalMemoryStatusEx,
    MEMORYSTATUSEX, RelationProcessorCore, SYSTEM_INFO, SYSTEM_LOGICAL_PROCESSOR_INFORMATION,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, GetDriveTypeW, GetLogicalDrives};

/// DRIVE_FIXED, from the Win32 drive-type enumeration (stable ABI value).
const DRIVE_FIXED: u32 = 3;

/// CF_UNICODETEXT, the clipboard format for plain Unicode text (stable ABI value).
const CF_UNICODETEXT: u32 = 13;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, GetCurrentProcess, OpenProcess, PROCESS_INFORMATION, PROCESS_QUERY_INFORMATION,
    PROCESS_SET_QUOTA, STARTUPINFOW, TerminateProcess, WaitForSingleObject, CREATE_NEW_CONSOLE,
    CREATE_NO_WINDOW, STARTF_USESTDHANDLES,
};
use windows_sys::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_DISABLED, ODS_SELECTED};
use windows_sys::Win32::UI::Shell::{
    ShellExecuteW, SHBrowseForFolderW, SHGetPathFromIDListW, BROWSEINFOW, BIF_RETURNONLYFSDIRS,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

// Static-control and button-state constants (kept here, spelled out, rather than pulled from a
// module that gates them behind another feature).
const SS_LEFT: u32 = 0x0000;
const BST_CHECKED: usize = 1;

/// The Windows 95/2000 3D face colour. Windows 10/11 themes answer 240,240,240 for
/// COLOR_3DFACE, which looks nothing like 1995: the dialog paints itself in the real thing and
/// the classic (non-themed) controls inherit it through WM_CTLCOLOR*.
const CLASSIC_FACE: u32 = 0x00C0_C0C0; // COLORREF 0x00BBGGRR = R192 G192 B192

/// Whether the card the launcher picked is an NVIDIA one (from its device id).
static GPU_NVIDIA: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// DLSS is NVIDIA's to offer: the switch is only shown, and only passed on, where it can work.
fn gpu_is_nvidia() -> bool {
    GPU_NVIDIA.load(std::sync::atomic::Ordering::Relaxed)
}

/// The folder Streamline's `sl.interposer.dll` and its plugins live in, if the user fetched them.
fn streamline_dir() -> Option<PathBuf> {
    let dir = exe_dir().join("engine").join("streamline").join("Streamline").join("bin").join("x64");
    dir.join("sl.interposer.dll").is_file().then_some(dir)
}

/// Where the engine's own F1 menu keeps what it changed: `victory-settings.txt`, in
/// `VICTORY_HOME` when it is set, else `%LOCALAPPDATA%\victory`.
fn menu_settings_path() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("VICTORY_HOME") {
        return Some(PathBuf::from(home).join("victory-settings.txt"));
    }
    std::env::var_os("LOCALAPPDATA").map(|base| PathBuf::from(base).join("victory").join("victory-settings.txt"))
}

/// What the mouse switch puts in the environment.
///
/// On: the bindings file turns the engine's stand-in pad on, and the native 1:1 hook is turned
/// off so both kernels aim the same way. Off: the switch is turned off out loud rather than left
/// absent, because "absent" lets a value the F1 menu saved earlier keep the keyboard-and-mouse
/// path on, and a real pad then answered nothing.
fn mouse_env(mouse: bool, bindings: Option<&std::path::Path>) -> Vec<(&'static str, Option<String>)> {
    match (mouse, bindings) {
        (true, Some(path)) => vec![
            ("VICTORY_MNK_BINDINGS", Some(path.display().to_string())),
            ("VICTORY_NATIVE_MOUSE", Some("0".to_string())),
        ],
        (false, _) => vec![
            ("VICTORY_MNK", Some("0".to_string())),
            ("VICTORY_MOUSE_CAPTURE", Some("0".to_string())),
            ("VICTORY_MNK_BINDINGS", None),
        ],
        (true, None) => Vec::new(),
    }
}
/// What the F1 menu saved for `name`, the last line winning as it does in the engine.
///
/// The menu writes this file and `victory play` puts it over its own settings at every start.
/// This launcher starts `victory run`, which does not read it, so without this a change made in
/// the menu never came back: it looked like the menu could not save.
fn menu_setting(name: &str) -> Option<String> {
    let text = std::fs::read_to_string(menu_settings_path()?).ok()?;
    let mut found = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            if key.trim() == name {
                found = Some(value.trim().to_string());
            }
        }
    }
    found
}

/// What the F1 menu's DLSS and frame-generation lines mean for the engine: whether DLSS is off,
/// which mode it runs, whether frame generation runs and at what multiple.
///
/// The menu writes `VICTORY_MENU_DLSS` (`off`, `quality`, `balanced`, `performance`,
/// `ultraperformance`, `dlaa`) and `VICTORY_MENU_FRAMEGEN` (`0` off, `1..6` on, `2..6` the
/// multiple). `fallback_framegen` is the launcher's own switch, used when the menu saved nothing.
fn dlss_choice(
    saved_dlss: Option<&str>,
    saved_framegen: Option<&str>,
    fallback_framegen: bool,
) -> (bool, String, bool, u32) {
    let off = matches!(saved_dlss.map(str::trim), Some("off"));
    let mode = saved_dlss
        .map(str::trim)
        .filter(|m| !m.is_empty() && *m != "off")
        .unwrap_or("quality")
        .to_string();
    // `0` is an explicit "off", not a missing value: only a line that is absent or unreadable
    // leaves the launcher's own switch in charge.
    let saved = saved_framegen
        .map(str::trim)
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|n| *n <= 6);
    let on = match saved {
        Some(n) => n >= 1,
        None => fallback_framegen,
    };
    let times = saved.filter(|n| *n >= 2).unwrap_or(2);
    (off, mode, on, times)
}
/// The saved settings that are plain environment variables, in the order the file holds them.
///
/// The `VICTORY_MENU_*` names are the engine's launcher arguments, not variables, and the paths
/// stay this launcher's to choose, so both are left out.
fn menu_env() -> Vec<(String, String)> {
    const OURS: [&str; 20] = [
        "VICTORY_GAME_DIR",
        "VICTORY_FIDELITYFX_DIR",
        "VICTORY_FFX_FG_DIR",
        "VICTORY_STREAMLINE_DIR",
        // The launcher's own mouse switch owns these two: a value the F1 menu saved here would
        // turn the keyboard-and-mouse path back on over a real pad.
        "VICTORY_MNK",
        "VICTORY_MOUSE_CAPTURE",
        "VICTORY_MNK_BINDINGS",
    "VICTORY_FRAME_INTERVAL_US",
    "VICTORY_FRAMEGEN_X",
    "VICTORY_TEXTURE_ROOM_PERCENT",
    "VICTORY_MENU_DLSS",
    "VICTORY_MENU_FRAMEGEN",
    "VICTORY_MENU_FG_TYPE",
    "VICTORY_MENU_CONSOLE",
    "VICTORY_MENU_FPS",
    "VICTORY_MENU_S_RES",
        "VICTORY_NATIVE_MOUSE",
        "VICTORY_PIPELINE_BOOK",
        "VICTORY_CONFIG",
        "VICTORY_HOME",
    ];
    let Some(path) = menu_settings_path() else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if key.is_empty() || key.starts_with("VICTORY_MENU_") || OURS.contains(&key) {
            continue;
        }
        out.retain(|(k, _)| k != key);
        out.push((key.to_string(), value.to_string()));
    }
    out
}

static FACE_BRUSH: OnceLock<usize> = OnceLock::new();

/// The rule under the author's links.
static LINK_BRUSH: OnceLock<usize> = OnceLock::new();

fn link_brush() -> usize {
    *LINK_BRUSH.get_or_init(|| unsafe { CreateSolidBrush(0x00C8_0000) as usize })
}

/// The window size this program wants, kept so it can be put back after a full-screen game
/// changes the display mode (Windows otherwise squeezes the launcher into a sliver when it
/// comes back).
static DESIRED_SIZE: OnceLock<(i32, i32)> = OnceLock::new();

fn face_brush() -> usize {
    *FACE_BRUSH.get_or_init(|| unsafe { CreateSolidBrush(CLASSIC_FACE) as usize })
}

/// The classic 8 pt dialog font. DEFAULT_GUI_FONT is Segoe UI on Windows 10/11, which gives the
/// whole thing away; Microsoft Sans Serif (metrically MS Sans Serif) is the Win95/2000 one and
/// still falls back to a system CJK face for the Chinese labels.
static GUI_FONT: OnceLock<usize> = OnceLock::new();

fn gui_font() -> usize {
    *GUI_FONT.get_or_init(|| unsafe {
        let face = wide("Microsoft Sans Serif");
        CreateFontW(-11, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, pcw(&face)) as usize
    })
}

// ---------------------------------------------------------------- layout / ids

const CLIENT_W: i32 = 648;
const CLIENT_H: i32 = 686;

/// Window title, and the footer lines drawn at the bottom of the window. The author's name and
/// the licence stay in the footer and in the executable's version information, so the title bar
/// only carries the product and its version.
const TITLE: &str = "ViceBox V1.2.7";
const FOOTER_PRODUCT: &str = "ViceBox - Lightweight Launcher & 16GB Low-RAM Optimizer";
const FOOTER_LICENSE: &str =
    "Copyright (C) 2026 @Swimmer · Licensed under the GNU General Public License v3.0 (GPL-3.0)";

const ID_GAME_EDIT: usize = 200;
const ID_BROWSE: usize = 102;
const ID_FIX_PAGEFILE: usize = 101;

const ID_KERNEL_RELEASE: usize = 210;
const ID_KERNEL_DIAG: usize = 211;
const ID_SERIES_S: usize = 220;
const ID_SERIES_X: usize = 221;
const ID_WINDOWED: usize = 230;

const ID_PRESET: usize = 300;
const ID_CLEAN_MEM: usize = 301;
const ID_BOOK: usize = 302;
const ID_MOUSE: usize = 303;
const ID_FRAMEGEN: usize = 304;
const ID_DLSS: usize = 305;
const ID_OLD_KERNEL: usize = 306;
const ID_KERNEL_VER: usize = 307;

/// The tools row.
const ID_REPAIR_RUNTIMES: usize = 206;
const ID_DIAGNOSTICS: usize = 207;
/// Opens the Chinese reference for the engine's own F1 menu.
const ID_F1_DOC: usize = 208;

/// The author's links, drawn as blue underlined text and opened by a click.
const ID_LINK_BILI: usize = 400;
const ID_LINK_GITHUB: usize = 401;

const LINK_BILI: &str = "https://space.bilibili.com/1270847498?spm_id_from=333.1007.0.0";
const LINK_GITHUB: &str = "https://github.com/Swimmer200809/ViceBoxMeM";

const ID_LAUNCH: usize = 201;
const ID_WARM: usize = 202;
const ID_SHADERS: usize = 203;
const ID_BACKUP: usize = 204;
const ID_OPEN_ENGINE: usize = 205;

const ID_T_PHYS: usize = 1000;
const ID_T_COMMIT: usize = 1001;
const ID_T_GPU: usize = 1002;
const ID_T_WARN: usize = 1003;
const ID_T_PRESET: usize = 1004;
const ID_T_NOTE: usize = 1005;
const ID_T_CPU: usize = 1007;
const ID_T_COPY: usize = 1008;
const ID_T_KEYS: usize = 1009;
const ID_T_GUIDE: usize = 1010;
const ID_STATUS: usize = 1006;

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// The executable a game folder must contain to be accepted.
const GAME_EXE: &str = "game_scarlett_master.exe";

// The settings every preset sets: they are about how the engine moves data around, not about how
// big the machine is, so they do not change from one computer to the next. Everything that DOES
// depend on the machine (thread counts, card budgets, console) is derived in `preset_settings`.
const BASE_ENV: &[(&str, &str)] = &[
    ("VICTORY_TEXTURE_NO_WAIT", "1"),
    ("VICTORY_RELAY", "2"),
    ("VICTORY_WIDE_BACK", "1"),
    ("VICTORY_CARD_REHASH_RUNS", "1"),
    ("VICTORY_JOIN_COPIES", "1"),
    ("VICTORY_INDIRECT_WINDOW", "1"),
    ("VICTORY_RELAY_COPY", "1"),
    ("VICTORY_CARD_STEPS", "2"),
    ("VICTORY_TITLE_PRIORITIES", "0"),
    ("VICTORY_SHOW_AFTER", "1"),
    ("VICTORY_AMBIENT", "0.8"),
    ("VICTORY_D3D12_DRED", "light"),
    ("VICTORY_MAP_THREADS", "auto"),
    ("VICTORY_PLACED_ORDER", "1"),
    (
        "VICTORY_WAVE_WIDE_ONLY",
        "6f225b641c5b0708,5dc3b25986622949,369cbe906ea72764,2cc4c197ee29e291",
    ),
    ("VICTORY_THIN", "1"),
    ("VICTORY_JOIN_PARTS", "8"),
    ("VICTORY_UPLOAD_AHEAD", "1"),
    ("VICTORY_INDIRECT_BATCH", "2"),
    ("VICTORY_CARD_RESERVE_BUDGETS", "1"),
    ("VICTORY_CARD_BUFFERS_MIN_KB", "64"),
];

/// Every environment variable this launcher may set, so a preset change can clear the leftovers
/// of the previous one instead of merging two presets together.
const MANAGED_ENV: &[&str] = &[
    "VICTORY_TEXTURE_NO_WAIT",
    "VICTORY_RELAY",
    "VICTORY_WIDE_BACK",
    "VICTORY_CARD_REHASH_RUNS",
    "VICTORY_JOIN_COPIES",
    "VICTORY_INDIRECT_WINDOW",
    "VICTORY_RELAY_COPY",
    "VICTORY_CARD_STEPS",
    "VICTORY_TITLE_PRIORITIES",
    "VICTORY_SHOW_AFTER",
    "VICTORY_AMBIENT",
    "VICTORY_D3D12_DRED",
    "VICTORY_MAP_THREADS",
    "VICTORY_PLACED_ORDER",
    "VICTORY_WAVE_WIDE_ONLY",
    "VICTORY_THIN",
    "VICTORY_JOIN_PARTS",
    "VICTORY_UPLOAD_AHEAD",
    "VICTORY_INDIRECT_BATCH",
    "VICTORY_CARD_RESERVE_BUDGETS",
    "VICTORY_CARD_BUFFERS_MIN_KB",
    "VICTORY_THIN_THREADS",
    "VICTORY_UNDER_THREADS",
    "VICTORY_LAND_THREADS",
    "VICTORY_CARD_BUFFERS_MB",
    "VICTORY_CARD_WINDOWS_MB",
    "VICTORY_FULLSCREEN",
    "VICTORY_PANEL",
    "VICTORY_GAME_DIR",
    // The November 2026 engine renamed this one: `VICTORY_FFX_DIR` is no longer read, and FSR
    // would silently go missing without the new name.
    "VICTORY_FIDELITYFX_DIR",
    "VICTORY_SAFE",
    // Recording the pipeline book is what makes `warm` able to do anything at all; see
    // BOOK_PIPELINES below.
    "VICTORY_PIPELINE_BOOK",
    "VICTORY_GAMEPAD_MOUSE",
    // Set by the presets on a machine of eight cores or fewer.
    "VICTORY_PIPELINE_WORKERS",
    // Frame generation needs both the switch and the folder its signed DLL lives in.
    "VICTORY_FRAMEGEN",
    "VICTORY_FFX_FG_DIR",
    // DLSS through NVIDIA's Streamline layer, and the mouse hook the 11.29 kernel has of its own.
    "VICTORY_DLSS",
    "VICTORY_DLSS_MODE",
    "VICTORY_STREAMLINE_DIR",
    "VICTORY_NATIVE_MOUSE",
    "VICTORY_MNK",
    "VICTORY_FSR_FRAMEGEN",
    "VICTORY_MNK_BINDINGS",
    "VICTORY_FRAME_INTERVAL_US",
    "VICTORY_FRAMEGEN_X",
    "VICTORY_TEXTURE_ROOM_PERCENT",
    "VICTORY_MENU_DLSS",
    "VICTORY_MENU_FRAMEGEN",
    "VICTORY_MENU_FG_TYPE",
    "VICTORY_MENU_CONSOLE",
    "VICTORY_MENU_FPS",
    "VICTORY_MENU_S_RES",
    "VICTORY_MOUSE_CAPTURE",
    // What the November 2026 engine recommends for a machine short of memory: the working set
    // ceiling, levels read on demand, files read past the file cache, title buffers used in
    // place, and windows cut on 64 KiB with their tails.
    "VICTORY_WORKING_SET_MB",
    "VICTORY_LEVELS_ON_DEMAND",
    "VICTORY_DSTORAGE_IO",
    "VICTORY_INPLACE",
    "VICTORY_WINDOW_KB",
    "VICTORY_WINDOW_TAILS",
    "VICTORY_PLACED_FILL_REDIRECT",
];

/// `warm` works from a book of the pipelines the title has created, and the engine only writes
/// that book while the title runs with `VICTORY_PIPELINE_BOOK=1`. Without it the book is missing,
/// `warm --used` prints "0 pipelines known" and exits in under a second: the button looked like it
/// did nothing because there was nothing to warm. Recording is on by default here, so warming
/// becomes possible after one session of play.
const BOOK_ENV: &str = "VICTORY_PIPELINE_BOOK";

/// `VICTORY_MOUSE=1` turns the mouse into camera and triggers. The keyboard is already a pad in
/// the engine, with no setting: W/A/S/D left stick, I/J/K/L right stick, Z and C the triggers,
/// Q and E the shoulders, Enter A, Backspace B, X and Y those buttons, the arrows the d-pad,
/// Esc the menu button and Tab the view button.


/// The keyboard mapping the engine applies on its own, shown in the window so nobody has to
/// guess it.
const KEYS_HINT: &str =
    "键盘已可直接当手柄：WASD 移动 · IJKL 视角 · Z/C 扳机 · Q/E 肩键 · 回车 A · Esc 菜单 · 方向键十字键";

// ---------------------------------------------------------------- presets

/// Which engine the launcher starts.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum KernelChoice {
    /// The 11.29.1 kernel shipped as `engine\victory-release.exe`.
    #[default]
    Current,
    /// The 11.28.3 kernel, kept for its steadier memory use: `engine\1128\victory.exe`.
    Old,
    /// The AMD fork (Copperframe / VIctory-RDNA): `engine\amd\victory.exe`.
    Amd,
}

impl KernelChoice {
    const ALL: [Self; 3] = [Self::Current, Self::Old, Self::Amd];

    fn id(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Old => "old",
            Self::Amd => "amd",
        }
    }

    fn from_id(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.id() == text.trim())
    }

    fn label(self) -> &'static str {
        match self {
            Self::Current => "11.29.1（最新）",
            Self::Old => "11.28.3（稳定，内存占用低）",
            Self::Amd => "AMD 专用（A 卡推荐）",
        }
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|k| *k == self).unwrap_or(0)
    }
}

/// The performance tiers. `Auto` picks one from the memory and card the self-check found, so the
/// launcher fits a machine it has never seen; the others let the user ask for less or more.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Preset {
    Auto,
    Saver,
    Laptop,
    Mid,
    Desktop,
}

impl Preset {
    const ALL: [Preset; 5] = [
        Preset::Auto,
        Preset::Saver,
        Preset::Laptop,
        Preset::Mid,
        Preset::Desktop,
    ];

    fn label(self) -> &'static str {
        match self {
            Preset::Auto => "自动（按自检结果选择）",
            Preset::Saver => "最低配 · 省内存优先（8GB 内存 / 4GB 显存起）",
            Preset::Laptop => "笔记本 · 均衡（16GB 内存 / 8GB 显存起）",
            Preset::Mid => "中配 · 画质优先（32GB 内存 / 12GB 显存起）",
            Preset::Desktop => "高配 · 台式机（48GB 内存 / 16GB 显存起）",
        }
    }

    fn from_id(id: usize) -> Preset {
        match id {
            1 => Preset::Saver,
            2 => Preset::Laptop,
            3 => Preset::Mid,
            4 => Preset::Desktop,
            _ => Preset::Auto,
        }
    }

    fn id(self) -> usize {
        match self {
            Preset::Auto => 0,
            Preset::Saver => 1,
            Preset::Laptop => 2,
            Preset::Mid => 3,
            Preset::Desktop => 4,
        }
    }

    /// `Auto` follows the memory table: a machine rated "cannot run" gets the thriftiest preset,
    /// one rated "enough" gets the roomiest.
    fn resolve(self, ram_tier: Tier) -> Preset {
        match self {
            Preset::Auto => match ram_tier {
                Tier::Enough => Preset::Desktop,
                Tier::LooksEnough => Preset::Mid,
                Tier::Barely => Preset::Laptop,
                _ => Preset::Saver,
            },
            other => other,
        }
    }
}

/// What a preset turns into on a given machine.
struct Settings {
    /// (thin, under, land) threads.
    threads: (usize, usize, usize),
    /// (card buffers, card windows) in MB.
    budgets: (u64, u64),
    series_s: bool,
    note: &'static str,
}

/// Thread counts from the core count, in the same proportions as the profile that was measured
/// on this laptop: 24 cores became 12 / 8 / 6. An 8-core machine becomes 6 / 2 / 2, a 32-core one
/// 24 / 15 / 12, so nothing is tied to one computer.
fn threads_for(cores: usize, scale_pct: u64) -> (usize, usize, usize) {
    let cores = cores.clamp(4, 128) as u64;
    let scaled = |divisor: u64| -> usize {
        let base = cores / divisor;
        ((base * scale_pct / 100).max(2)) as usize
    };
    (scaled(2), scaled(3), scaled(4))
}

/// The number of physical cores. `dwNumberOfProcessors` counts logical ones (this laptop reports
/// 32 for 24 cores), and busying 32 threads on 24 cores is not what was measured, so the physical
/// count comes from the processor-relationship list. Falls back to the logical count if the call
/// is unavailable.
fn physical_cores(logical: usize) -> usize {
    unsafe {
        let mut bytes = 0u32;
        GetLogicalProcessorInformation(std::ptr::null_mut(), &mut bytes);
        if bytes == 0 {
            return logical;
        }
        let entries = bytes as usize / size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>();
        let mut buf: Vec<SYSTEM_LOGICAL_PROCESSOR_INFORMATION> = Vec::with_capacity(entries + 1);
        if GetLogicalProcessorInformation(buf.as_mut_ptr(), &mut bytes) == 0 {
            return logical;
        }
        let count = bytes as usize / size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>();
        buf.set_len(count);
        let cores = buf
            .iter()
            .filter(|entry| entry.Relationship == RelationProcessorCore)
            .count();
        if cores == 0 {
            logical
        } else {
            cores
        }
    }
}

/// Card budgets from the VRAM, again in the proportions measured here: 12 GB became 1536 MB of
/// buffers and 1024 MB of windows. Rounded to the nearest 64 MB so a card reporting 12282 MB
/// still yields the round 1536 rather than 1472 or 1535, and clamped so a 4 GB card does not get
/// a budget that cannot fit while a 24 GB card does not reserve more than it can use.
fn budgets_for(vram: u64, buffers_div: u64, windows_div: u64, ceil: (u64, u64)) -> (u64, u64) {
    let mb = vram / (1024 * 1024);
    let step = |value: u64| ((value + 32) / 64) * 64;
    let buffers = if mb == 0 { 512 } else { step(mb / buffers_div.max(1)) };
    let windows = if mb == 0 { 256 } else { step(mb / windows_div.max(1)) };
    (buffers.clamp(256, ceil.0), windows.clamp(128, ceil.1))
}

fn preset_settings(preset: Preset, ram_tier: Tier, cores: usize, vram: u64) -> Settings {
    let preset = preset.resolve(ram_tier);
    match preset {
        Preset::Saver => Settings {
            threads: threads_for(cores, 75),
            budgets: budgets_for(vram, 12, 16, (1024, 640)),
            series_s: true,
            note: "720p，能省就省：线程与显存预算都收到最低",
        },
        Preset::Laptop => Settings {
            threads: threads_for(cores, 100),
            budgets: budgets_for(vram, 8, 12, (2048, 1280)),
            series_s: true,
            note: "720p + FSR 放大，笔记本的均衡档",
        },
        Preset::Mid => Settings {
            threads: threads_for(cores, 125),
            budgets: budgets_for(vram, 6, 8, (3072, 1536)),
            series_s: true,
            note: "720p + FSR，给足线程与显存预算",
        },
        Preset::Desktop => Settings {
            threads: threads_for(cores, 150),
            budgets: budgets_for(vram, 4, 6, (6144, 3072)),
            series_s: false,
            note: "Series X 原生分辨率，最吃显存，台式机专用",
        },
        // resolve() never returns Auto.
        Preset::Auto => unreachable!(),
    }
}

/// The variables that size the card. The automatic tier leaves them to the engine.
const CARD_BUDGET_ENV: [&str; 4] = [
    "VICTORY_CARD_RESERVE_BUDGETS",
    "VICTORY_CARD_BUFFERS_MIN_KB",
    "VICTORY_CARD_BUFFERS_MB",
    "VICTORY_CARD_WINDOWS_MB",
];

/// The environment a preset means on this machine, in a stable order.
///
/// Two settings used to be spelled out for every tier and are not any more, because the engine
/// learned to size them itself (Vice-Tay, November 2026):
/// - **the card budgets.** The engine now picks a measured memory profile from the card it finds
///   (1536/1024 MB for a 10–19 GB NVIDIA card, its own defaults elsewhere); that profile measured
///   27.5 fps against 16.4 for the blanket settings it replaced. Anything set here overrides it,
///   so the automatic tier says nothing about the card and the named tiers still do, on purpose.
/// - **the pipeline workers.** Three of them on a machine of eight cores or fewer, where the
///   engine's default of ten left pipelines unmade at the start of the world.
fn preset_env(preset: Preset, ram_tier: Tier, cores: usize, vram: u64) -> Vec<(String, String)> {
    let s = preset_settings(preset, ram_tier, cores, vram);
    let automatic = preset == Preset::Auto;
    let mut out: Vec<(String, String)> = BASE_ENV
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    if automatic {
        out.retain(|(key, _)| !CARD_BUDGET_ENV.contains(&key.as_str()));
    }
    out.push(("VICTORY_THIN_THREADS".into(), s.threads.0.to_string()));
    out.push(("VICTORY_UNDER_THREADS".into(), s.threads.1.to_string()));
    out.push(("VICTORY_LAND_THREADS".into(), s.threads.2.to_string()));
    if !automatic {
        out.push(("VICTORY_CARD_BUFFERS_MB".into(), s.budgets.0.to_string()));
        out.push(("VICTORY_CARD_WINDOWS_MB".into(), s.budgets.1.to_string()));
    }
    if cores <= 8 {
        out.push(("VICTORY_PIPELINE_WORKERS".into(), "3".into()));
    }
    out
}

// ---------------------------------------------------------------- helpers

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn pcw(s: &[u16]) -> *const u16 {
    s.as_ptr()
}

unsafe fn text_of(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn fmt_gib(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / GIB)
}

unsafe fn set_text(hwnd: HWND, s: &str) {
    let w = wide(s);
    SetWindowTextW(hwnd, pcw(&w));
}

unsafe fn get_text(hwnd: HWND) -> String {
    let len = GetWindowTextLengthW(hwnd);
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    let got = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    buf.truncate(got.max(0) as usize);
    text_of(&buf)
}

// ---------------------------------------------------------------- what the machine has

/// The four tiers of the tables this launcher rates hardware with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tier {
    Enough,
    LooksEnough,
    Barely,
    Cannot,
    Unknown,
}

impl Tier {
    fn label(self) -> &'static str {
        match self {
            Tier::Enough => "足够",
            Tier::LooksEnough => "看起来够用",
            Tier::Barely => "勉强够用",
            Tier::Cannot => "无法运行",
            Tier::Unknown => "未识别",
        }
    }

    /// Green, amber, orange, red; grey for a name the tables do not know.
    fn color(self) -> u32 {
        match self {
            Tier::Enough => 0x0000_7A00,      // RGB(0,122,0)
            Tier::LooksEnough => 0x0000_78AA, // RGB(170,120,0)
            Tier::Barely => 0x0000_50C8,      // RGB(200,80,0)
            Tier::Cannot => 0x0000_00C8,      // RGB(200,0,0)
            Tier::Unknown => 0x0050_5050,
        }
    }
}

/// Memory, by the table: under 16 GB cannot run, 16 GB barely, 32 GB looks enough, 48 GB and
/// more is enough. A "16 GB" machine reports about 15.7 GiB, hence the 14.5 step.
fn classify_ram(bytes: u64) -> Tier {
    let gib = bytes as f64 / GIB;
    if gib >= 47.0 {
        Tier::Enough
    } else if gib >= 30.0 {
        Tier::LooksEnough
    } else if gib >= 14.5 {
        Tier::Barely
    } else {
        Tier::Cannot
    }
}

/// The 3- to 5-digit numbers in a model name ("RTX 4080 Laptop" -> [4080], "i9-14900HX" ->
/// [14900]).
fn digit_groups(text: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let mut run = String::new();
    for c in text.chars() {
        if c.is_ascii_digit() {
            run.push(c);
        } else if !run.is_empty() {
            if (3..=5).contains(&run.len()) {
                out.push(run.parse().unwrap_or(0));
            }
            run.clear();
        }
    }
    if (3..=5).contains(&run.len()) {
        out.push(run.parse().unwrap_or(0));
    }
    out
}

/// The card's tier, from the model number in its name (the rows of the GPU table).
fn classify_gpu(raw: &str) -> Tier {
    let up = raw.to_uppercase();
    let n = digit_groups(&up)
        .into_iter()
        .find(|&v| (200..=9999).contains(&v))
        .unwrap_or(0);
    // The name is whatever the user put in `DeviceDesc`, so it may not carry the vendor word at
    // all ("RTX 5090" instead of "NVIDIA GeForce RTX 5090"): the model prefix is enough.
    let nvidia = up.contains("NVIDIA") || up.contains("GEFORCE") || up.contains("RTX") || up.contains("GTX");
    let amd = up.contains("AMD") || up.contains("RADEON") || up.contains("RX ");
    let intel = up.contains("INTEL") || up.contains("ARC");
    if nvidia {
        if up.contains("RTX") {
            return match n {
                5000..=5999 => {
                    if n >= 5080 {
                        Tier::Enough
                    } else {
                        Tier::LooksEnough
                    }
                }
                4000..=4999 => {
                    if n >= 4080 {
                        Tier::Enough
                    } else if n >= 4060 {
                        Tier::LooksEnough
                    } else {
                        Tier::Barely
                    }
                }
                3000..=3999 => {
                    if n >= 3070 {
                        Tier::LooksEnough
                    } else {
                        Tier::Barely
                    }
                }
                2000..=2999 => Tier::Barely,
                _ => Tier::Unknown,
            };
        }
        // GTX 1660 and below, the old MX series: cannot run, per the table.
        return Tier::Cannot;
    }
    if amd {
        if up.contains("VEGA") || up.contains("RX 5") {
            return Tier::Cannot;
        }
        // The 7600M XT is the table's floor for AMD laptops.
        if up.contains("7600M") {
            return Tier::Enough;
        }
        return match n {
            7900..=7999 | 7800..=7899 => Tier::Enough,
            6700..=7799 => Tier::LooksEnough,
            6600..=6699 => Tier::Barely,
            500..=599 => Tier::Cannot,
            _ => Tier::Unknown,
        };
    }
    if intel {
        if up.contains("A770") || up.contains("B580") {
            return Tier::Enough;
        }
        if up.contains("A750") || up.contains("A580") {
            return Tier::LooksEnough;
        }
        if up.contains("A380") {
            return Tier::Barely;
        }
        return Tier::Cannot;
    }
    Tier::Unknown
}

/// The display class GUID, shared by every graphics adapter Windows knows.
const DISPLAY_CLASS_GUID: &str = "{4d36e968-e325-11ce-bfc1-08002be10318}";

/// A `DeviceDesc` value looks like `@oem12.inf,%nvidia_dev.27a0%;NVIDIA GeForce RTX 4080 Laptop
/// GPU`; only the text after the last `;` is the name. A value the user typed by hand is returned
/// as it is.
fn clean_device_desc(raw: &str) -> String {
    let trimmed = raw.trim();
    let name = match trimmed.rfind(';') {
        Some(pos) => &trimmed[pos + 1..],
        None => trimmed,
    };
    name.trim().to_string()
}

/// The subkeys of a registry key.
unsafe fn registry_subkeys(key: HKEY) -> Vec<String> {
    let mut out = Vec::new();
    let mut index = 0u32;
    loop {
        let mut name = [0u16; 512];
        let mut len = name.len() as u32;
        let rc = RegEnumKeyExW(
            key,
            index,
            name.as_mut_ptr(),
            &mut len,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        if rc != 0 || len == 0 {
            break;
        }
        out.push(text_of(&name[..len as usize]));
        index += 1;
    }
    out
}

/// Every display device's `DeviceDesc`, keyed by the driver key it points at (`{4d36e968-…}\0000`).
///
/// Windows keeps the user-visible adapter name on the device instance under `Enum`, not in the
/// class key, and that is the value a user can edit to have the launcher see a different card. It
/// is therefore the one this launcher reads, and it is used exactly as written.
unsafe fn enum_device_names() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for root in [
        r"SYSTEM\CurrentControlSet\Enum\PCI",
        r"SYSTEM\CurrentControlSet\Enum\Root",
    ] {
        let path = wide(root);
        let mut top: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, pcw(&path), 0, KEY_READ, &mut top) != 0 {
            continue;
        }
        for device in registry_subkeys(top) {
            let device_name = wide(&device);
            let mut device_key: HKEY = std::ptr::null_mut();
            if RegOpenKeyExW(top, pcw(&device_name), 0, KEY_READ, &mut device_key) != 0 {
                continue;
            }
            for instance in registry_subkeys(device_key) {
                let instance_name = wide(&instance);
                let mut instance_key: HKEY = std::ptr::null_mut();
                if RegOpenKeyExW(device_key, pcw(&instance_name), 0, KEY_READ, &mut instance_key)
                    != 0
                {
                    continue;
                }
                let class = registry_string(instance_key, "ClassGUID").unwrap_or_default();
                if class.eq_ignore_ascii_case(DISPLAY_CLASS_GUID) {
                    if let Some(raw) = registry_string(instance_key, "DeviceDesc") {
                        let desc = clean_device_desc(&raw);
                        let driver = registry_string(instance_key, "Driver").unwrap_or_default();
                        if !desc.is_empty() && !driver.is_empty() {
                            out.push((driver.to_ascii_lowercase(), desc));
                        }
                    }
                }
                RegCloseKey(instance_key);
            }
            RegCloseKey(device_key);
        }
        RegCloseKey(top);
    }
    out
}

/// The display adapter's name and memory, read from the registry.
///
/// The class key holds every adapter Windows knows, virtual displays included (this machine lists
/// a "GameViewer Virtual Display Adapter" beside the real card), so the entries are scored by
/// their hardware path -- a PCI device beats a software one, a discrete card beats an integrated
/// one, and anything rooted in `Root\` is pushed to the bottom. The score never looks at the
/// name, because the name is the part the user edits.
unsafe fn gpu_name_from_registry() -> Option<(String, u64)> {
    let names = enum_device_names();
    let class = wide(&format!(
        r"SYSTEM\CurrentControlSet\Control\Class\{}",
        DISPLAY_CLASS_GUID
    ));
    let mut key: HKEY = std::ptr::null_mut();
    if RegOpenKeyExW(HKEY_LOCAL_MACHINE, pcw(&class), 0, KEY_READ, &mut key) != 0 {
        return None;
    }
    let mut best: Option<(i32, String, u64)> = None;
    for sub in registry_subkeys(key) {
        let sub_name = wide(&sub);
        let mut child: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(key, pcw(&sub_name), 0, KEY_READ, &mut child) != 0 {
            continue;
        }
        // The device instance's DeviceDesc first: that is the name the user can set. The class
        // key's DriverDesc is only a fallback for a device that has no instance entry.
        let driver_ref = format!("{}\\{}", DISPLAY_CLASS_GUID, sub).to_ascii_lowercase();
        let name = names
            .iter()
            .find(|(reference, _)| *reference == driver_ref)
            .map(|(_, desc)| desc.clone())
            .or_else(|| registry_string(child, "DriverDesc").map(|raw| clean_device_desc(&raw)));
        if let Some(name) = name.filter(|name| !name.is_empty()) {
            let id = registry_string(child, "MatchingDeviceId")
                .unwrap_or_default()
                .to_uppercase();
            let mut score = 0i32;
            if id.contains("PCI\\VEN_") {
                score += 10;
            }
            if id.contains("VEN_10DE") || id.contains("VEN_1002") {
                score += 8;
            } else if id.contains("VEN_8086") {
                score += 3; // an integrated GPU still beats a software adapter
            }
            if id.starts_with("ROOT\\") || id.contains("\\SWD\\") {
                score -= 100;
            }
            if best.as_ref().is_none_or(|(best_score, _, _)| score > *best_score) {
                // Which maker the card is from, so the DLSS switch can be offered only where it can
                // work. Read from the device id, not the name: the name is the user's to edit.
                GPU_NVIDIA.store(id.contains("VEN_10DE"), Ordering::Relaxed);
                // The card's own memory is in the same key; it is not shown, but the presets size
                // their budgets from it.
                let vram = registry_u64(child, "HardwareInformation.qwMemorySize").unwrap_or(0);
                best = Some((score, name, vram));
            }
        }
        RegCloseKey(child);
    }
    RegCloseKey(key);
    best.map(|(_, name, vram)| (name, vram))
}

/// A REG_QWORD value.
unsafe fn registry_u64(key: HKEY, value: &str) -> Option<u64> {
    let name = wide(value);
    let mut kind = 0u32;
    let mut bytes = 0u32;
    if RegQueryValueExW(
        key,
        pcw(&name),
        std::ptr::null_mut(),
        &mut kind,
        std::ptr::null_mut(),
        &mut bytes,
    ) != 0
        || bytes < 8
    {
        return None;
    }
    let mut buf = [0u8; 8];
    let mut got = 8u32;
    if RegQueryValueExW(
        key,
        pcw(&name),
        std::ptr::null_mut(),
        &mut kind,
        buf.as_mut_ptr(),
        &mut got,
    ) != 0
    {
        return None;
    }
    Some(u64::from_le_bytes(buf))
}

/// The letters right after a model number ("I7-13700H" -> "H", "I5-13600K" -> "K").
fn model_suffix(text: &str, n: u32) -> String {
    let needle = n.to_string();
    let Some(pos) = text.find(&needle) else {
        return String::new();
    };
    text[pos + needle.len()..]
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_uppercase()
}

/// The processor's tier, from its model name (the rows of the CPU table). Intel models carry
/// their generation in the leading digits (`i5-10400` -> generation 10, `i9-13950HX` -> 13);
/// AMD Ryzen ones are banded by series, as the table bands them.
fn classify_cpu(raw: &str) -> Tier {
    let up = raw.to_uppercase();
    let n = digit_groups(&up)
        .into_iter()
        .find(|&v| (100..=99999).contains(&v))
        .unwrap_or(0);
    let intel = up.contains("INTEL")
        || up.contains("CELERON")
        || up.contains("PENTIUM")
        || up.contains("ULTRA");
    // "16-Core Processor" in an AMD name also says CORE, so AMD is settled first.
    let amd = up.contains("RYZEN") || up.contains("AMD");
    if intel && !amd {
        if up.contains("CELERON") || up.contains("PENTIUM") || up.contains("ATOM") {
            return Tier::Cannot;
        }
        if up.contains("ULTRA 9") || up.contains("ULTRA 7") {
            return Tier::Enough;
        }
        if up.contains("ULTRA 5") {
            return Tier::LooksEnough;
        }
        let (generation, sku) = if n >= 1000 { (n / 1000, n % 1000) } else { (0, 0) };
        // The letters right after the model number: H/HX/U/P/G mean a laptop part, K/F/T a
        // desktop one. The table rates the two columns differently (i7-13700H looks enough,
        // i7-13700K is above the i5-13600K floor).
        let suffix = model_suffix(&up, n);
        let laptop = suffix.chars().any(|c| "HUPG".contains(c));
        let segment = if up.contains("I9") {
            9
        } else if up.contains("I7") {
            7
        } else if up.contains("I5") {
            5
        } else if up.contains("I3") {
            3
        } else {
            0
        };
        return match segment {
            // The table's floor for Intel is "13/14th gen i5-13600K and above", and it names the
            // HX parts (i9-13950HX) as desktop-class.
            9 => {
                if suffix.starts_with("HX") || (generation >= 12 && !laptop) {
                    Tier::Enough
                } else if generation >= 11 {
                    Tier::LooksEnough
                } else if generation >= 8 {
                    Tier::Barely
                } else {
                    Tier::Cannot
                }
            }
            7 => {
                if generation >= 13 && !laptop {
                    Tier::Enough
                } else if generation >= 11 {
                    Tier::LooksEnough
                } else if generation >= 8 {
                    Tier::Barely
                } else {
                    Tier::Cannot
                }
            }
            5 => {
                if generation >= 13 && !laptop && sku >= 600 {
                    Tier::Enough
                } else if generation >= 12 {
                    Tier::LooksEnough
                } else if generation >= 8 {
                    Tier::Barely
                } else {
                    Tier::Cannot
                }
            }
            3 => Tier::Cannot,
            _ => Tier::Unknown,
        };
    }
    if up.contains("RYZEN") || up.contains("AMD") {
        if up.contains("ATHLON") || up.contains("FX-") || up.contains("A10") || up.contains("A8") {
            return Tier::Cannot;
        }
        let segment = if up.contains("RYZEN 9") {
            9
        } else if up.contains("RYZEN 7") {
            7
        } else if up.contains("RYZEN 5") {
            5
        } else if up.contains("RYZEN 3") {
            3
        } else {
            0
        };
        if segment == 3 && n < 2000 {
            return Tier::Cannot;
        }
        // 7000 and 9000 series are the table's "enough"; 5000 and 6000 look enough; 2000-4000
        // barely.
        return if n >= 7000 {
            Tier::Enough
        } else if n >= 5000 {
            Tier::LooksEnough
        } else if n >= 2000 {
            Tier::Barely
        } else {
            Tier::Cannot
        };
    }
    Tier::Unknown
}

/// The processor name, from the registry's hardware description key.
unsafe fn cpu_name_from_registry() -> Option<String> {
    let sub = wide(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0");
    let mut key: HKEY = std::ptr::null_mut();
    if RegOpenKeyExW(HKEY_LOCAL_MACHINE, pcw(&sub), 0, KEY_READ, &mut key) != 0 {
        return None;
    }
    let name = registry_string(key, "ProcessorNameString");
    RegCloseKey(key);
    name
}

unsafe fn registry_string(key: HKEY, value: &str) -> Option<String> {
    let name = wide(value);
    let mut kind = 0u32;
    let mut bytes = 0u32;
    if RegQueryValueExW(
        key,
        pcw(&name),
        std::ptr::null_mut(),
        &mut kind,
        std::ptr::null_mut(),
        &mut bytes,
    ) != 0
        || bytes == 0
    {
        return None;
    }
    let mut buf = vec![0u8; bytes as usize + 2];
    if RegQueryValueExW(
        key,
        pcw(&name),
        std::ptr::null_mut(),
        &mut kind,
        buf.as_mut_ptr(),
        &mut bytes,
    ) != 0
    {
        return None;
    }
    let units: Vec<u16> = buf
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    Some(text_of(&units))
}

// ---------------------------------------------------------------- state

struct State {
    hwnd: isize,
    game_dir: PathBuf,
    phys_bytes: u64,
    commit_limit: u64,
    commit_free: u64,
    gpu_name: String,
    gpu_tier: Tier,
    vram_bytes: u64,
    cpu_name: String,
    cpu_tier: Tier,
    cpu_cores: usize,
    logical_cores: usize,
    ram_tier: Tier,
    warn: bool,
    kernel_release: bool,
    series_s: bool,
    windowed: bool,
    preset: Preset,
    preset_env: Vec<(String, String)>,
    clean_mem: bool,
    /// Record the pipeline book while the title runs (`VICTORY_PIPELINE_BOOK=1`), which is what
    /// makes the warm button able to do anything.
    record_book: bool,
    /// `VICTORY_MOUSE=1`: the mouse turns the camera and its buttons are the triggers. The
    /// keyboard needs no switch: the engine already maps it to the pad.
    mouse: bool,
    /// `VICTORY_FRAMEGEN=1`: FSR frame generation, which doubles the frames the card presents.
    /// Only honoured on the Series S console, which the engine enforces.
    framegen: bool,
    /// DLSS through Streamline (NVIDIA only).
    dlss: bool,
    /// Which engine to start: the current one, the older 11.28.3, or the AMD fork.
    kernel: KernelChoice,
    warn_hwnd: isize,
    copy_hwnd: isize,
    status_hwnd: isize,
    phys_hwnd: isize,
    gpu_hwnd: isize,
    cpu_hwnd: isize,
    phys_color: u32,
    gpu_color: u32,
    cpu_color: u32,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

fn st() -> MutexGuard<'static, State> {
    STATE
        .get_or_init(|| Mutex::new(State::probe()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

impl State {
    fn probe() -> State {
        let mut mem: MEMORYSTATUSEX = unsafe { zeroed() };
        mem.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        let mut phys = 0u64;
        let mut limit = 0u64;
        let mut free = 0u64;
        if unsafe { GlobalMemoryStatusEx(&mut mem) } != 0 {
            phys = mem.ullTotalPhys;
            limit = mem.ullTotalPageFile;
            free = mem.ullAvailPageFile;
        }
        let (gpu_name, vram) = unsafe { gpu_name_from_registry() }.unwrap_or_else(|| {
            (
                "未检测到显示适配器（注册表里没有）".to_string(),
                0u64,
            )
        });
        let gpu_tier = classify_gpu(&gpu_name);
        let cpu_name = unsafe { cpu_name_from_registry() }
            .unwrap_or_else(|| "未检测到处理器（注册表里没有）".to_string());
        let cpu_tier = classify_cpu(&cpu_name);
        // The number of logical processors, so thread counts fit whatever machine this is.
        let mut info: SYSTEM_INFO = unsafe { zeroed() };
        unsafe { GetSystemInfo(&mut info) };
        let logical = (info.dwNumberOfProcessors as usize).max(1);
        let cpu_cores = physical_cores(logical);
        let ram_tier = classify_ram(phys);
        // The engine wants more than a stock 16 GB laptop's page file: under 48 GB of commit
        // limit the 23-27 GB the title holds makes Windows thrash and the run abort with
        // 0xc0000409 once the commit charge runs out.
        let warn = phys <= 16 * (1u64 << 30) && limit < 48 * (1u64 << 30);
        let cfg = load_config();
        let preset = cfg.preset.unwrap_or(Preset::Auto);
        let resolved = preset.resolve(ram_tier);
        let env = preset_env(preset, ram_tier, cpu_cores, vram);
        State {
            hwnd: 0,
            game_dir: find_game_dir(&cfg),
            phys_bytes: phys,
            commit_limit: limit,
            commit_free: free,
            gpu_name,
            gpu_tier,
            vram_bytes: vram,
            cpu_name,
            cpu_tier,
            cpu_cores,
            logical_cores: logical,
            ram_tier,
            warn,
            kernel_release: !cfg.kernel_diag,
            series_s: preset_settings(resolved, ram_tier, cpu_cores, vram).series_s,
            windowed: cfg.windowed,
            preset,
            preset_env: env,
            clean_mem: if cfg.have_clean_mem { cfg.clean_mem } else { true },
            record_book: if cfg.have_record_book { cfg.record_book } else { true },
            mouse: cfg.have_mouse && cfg.mouse,
            framegen: if cfg.have_framegen { cfg.framegen } else { true },
            dlss: if cfg.have_dlss { cfg.dlss } else { true },
            kernel: cfg.kernel(),
            warn_hwnd: 0,
            copy_hwnd: 0,
            status_hwnd: 0,
            phys_hwnd: 0,
            gpu_hwnd: 0,
            cpu_hwnd: 0,
            phys_color: 0,
            gpu_color: 0,
            cpu_color: 0,
        }
    }

    fn engine_dir(&self) -> PathBuf {
        exe_dir().join("engine")
    }

    fn engine_exe(&self) -> PathBuf {
        // A card without DLSS gets the AMD fork whatever the menu says: that fork is the one
        // tuned for it, and the other two would run without any upscaler. If its executable is
        // missing the choice falls back to the current release build rather than failing to start.
        if !gpu_is_nvidia() {
            let amd = self.engine_dir().join("amd").join("victory.exe");
            if amd.is_file() {
                return amd;
            }
        }
        // The older kernels are kept whole and untouched: one executable each, no diagnostics twin.
        match self.kernel {
            KernelChoice::Old => return self.engine_dir().join("1128").join("victory.exe"),
            KernelChoice::Amd => return self.engine_dir().join("amd").join("victory.exe"),
            KernelChoice::Current => {}
        }
        self.engine_dir().join(if self.kernel_release {
            "victory-release.exe"
        } else {
            "victory-diag.exe"
        })
    }

    fn game_exe(&self) -> PathBuf {
        self.game_dir.join(GAME_EXE)
    }

    /// Re-derive the environment after the preset or the console changed.
    fn refresh_env(&mut self) {
        self.preset_env = preset_env(self.preset, self.ram_tier, self.cpu_cores, self.vram_bytes);
    }
}

/// The line that tells the user what the chosen preset actually does on this machine.
///
/// The automatic tier says nothing about the card's memory: since November 2026 the engine picks
/// a measured profile from the card itself, and quoting a number here that it will not be given
/// would be a lie.
fn preset_summary(preset: Preset, ram_tier: Tier, cores: usize, vram: u64) -> String {
    let resolved = preset.resolve(ram_tier);
    let s = preset_settings(resolved, ram_tier, cores, vram);
    let budgets = if preset == Preset::Auto {
        "显存预算交给引擎按显卡自选".to_string()
    } else {
        format!("显存预算 {}/{} MB", s.budgets.0, s.budgets.1)
    };
    format!(
        "{} · {} · 线程 {}/{}/{} · {}",
        preset_label(resolved),
        if s.series_s { "Series S 720p" } else { "Series X 原生" },
        s.threads.0,
        s.threads.1,
        s.threads.2,
        budgets
    )
}

/// The second line: what that preset is for, and which one `自动` landed on.
fn preset_note(preset: Preset, ram_tier: Tier, cores: usize, logical: usize, vram: u64) -> String {
    let resolved = preset.resolve(ram_tier);
    let s = preset_settings(resolved, ram_tier, cores, vram);
    format!(
        "{} · 本机 {} 核 / {} 线程 · {} 显存{}",
        s.note,
        cores,
        logical,
        if vram == 0 {
            "未识别".to_string()
        } else {
            format!("{} MB", vram / (1024 * 1024))
        },
        if preset == Preset::Auto {
            " · 自动档按内存档次选择"
        } else {
            ""
        }
    )
}

/// Where this launcher remembers the user's choices. Next to the executable, so a copied folder
/// keeps working, and small enough to read by eye.
fn config_path() -> PathBuf {
    exe_dir().join("ViceBox.ini")
}

#[derive(Default, Clone)]
struct Config {
    game_dir: Option<PathBuf>,
    preset: Option<Preset>,
    kernel_diag: bool,
    windowed: bool,
    clean_mem: bool,
    have_clean_mem: bool,
    /// `book=0` in ViceBox.ini turns the pipeline book off; it is on unless that line says so.
    record_book: bool,
    have_record_book: bool,
    /// `mouse=1` in ViceBox.ini: the mouse turns the camera. Off unless asked for.
    mouse: bool,
    have_mouse: bool,
    /// `framegen=0` in ViceBox.ini turns frame generation off; it is on unless that line says so.
    framegen: bool,
    have_framegen: bool,
    /// `dlss=0` in ViceBox.ini turns DLSS off; it is on unless that line says so, on an NVIDIA card.
    dlss: bool,
    have_dlss: bool,
    /// `kernelver=current|old|amd` in ViceBox.ini picks the engine; `old_kernel=1` from an
    /// older version is read as `old`.
    kernelver: KernelChoice,
    have_kernelver: bool,
}

impl Config {
    /// Which engine to start, with the older 11.28.3 kernel as a fresh install's default: it
    /// measured steadier than the current one on the machine this was tuned on.
    fn kernel(&self) -> KernelChoice {
        if self.have_kernelver {
            self.kernelver
        } else {
            KernelChoice::Old
        }
    }
}

fn load_config() -> Config {
    let mut cfg = Config::default();
    let Ok(text) = std::fs::read_to_string(config_path()) else {
        return cfg;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim().to_ascii_lowercase(), value.trim());
        match key.as_str() {
            "game_dir" => {
                if !value.is_empty() {
                    cfg.game_dir = Some(PathBuf::from(value));
                }
            }
            "preset" => {
                cfg.preset = match value.to_ascii_lowercase().as_str() {
                    "auto" => Some(Preset::Auto),
                    "saver" => Some(Preset::Saver),
                    "laptop" => Some(Preset::Laptop),
                    "mid" => Some(Preset::Mid),
                    "desktop" => Some(Preset::Desktop),
                    _ => None,
                }
            }
            "kernel" => cfg.kernel_diag = value.eq_ignore_ascii_case("diag"),
            "windowed" => cfg.windowed = value == "1",
            "clean_mem" => {
                cfg.clean_mem = value == "1";
                cfg.have_clean_mem = true;
            }
            "book" => {
                cfg.record_book = value == "1";
                cfg.have_record_book = true;
            }
            "mouse" => {
                cfg.mouse = value == "1";
                cfg.have_mouse = true;
            }
            "framegen" => {
                cfg.framegen = value == "1";
                cfg.have_framegen = true;
            }
            "dlss" => {
                cfg.dlss = value == "1";
                cfg.have_dlss = true;
            }
            "kernelver" => {
                cfg.kernelver = KernelChoice::from_id(value).unwrap_or(KernelChoice::Current);
                cfg.have_kernelver = true;
            }
            "old_kernel" => {
                cfg.kernelver = if value == "1" { KernelChoice::Old } else { KernelChoice::Current };
                cfg.have_kernelver = true;
            }
            _ => {}
        }
    }
    cfg
}

fn save_config(s: &State) {
    let preset = match s.preset {
        Preset::Auto => "auto",
        Preset::Saver => "saver",
        Preset::Laptop => "laptop",
        Preset::Mid => "mid",
        Preset::Desktop => "desktop",
    };
    let body = format!(
        "# ViceBox - Lightweight Launcher & 16GB Low-RAM Optimizer\n\
         # Copyright (C) 2026 @Swimmer\n\
         # Written by the launcher; edit by hand only while it is closed.\n\
         game_dir={}\n\
         preset={}\n\
         kernel={}\n\
         windowed={}\n\
         clean_mem={}\n\
         book={}\n\
         mouse={}\n\
         framegen={}\n\
         dlss={}\n\
         kernelver={}\n",
        s.game_dir.display(),
        preset,
        if s.kernel_release { "release" } else { "diag" },
        u8::from(s.windowed),
        u8::from(s.clean_mem),
        u8::from(s.record_book),
        u8::from(s.mouse),
        u8::from(s.framegen),
        u8::from(s.dlss),
        s.kernel.id(),
    );
    let _ = std::fs::write(config_path(), body);
}

/// An installation whose data archives add up to less than this is treated as a partial copy.
/// The complete body measured here has 121 GB across 12 archives (levels 70.9, audio 26.6,
/// movies 8.2); a folder holding only the executable and the small startup archives is not
/// playable, and this launcher must not silently pick one of those.
const COMPLETE_BODY_BYTES: u64 = 32 * 1024 * 1024 * 1024;

/// How good a candidate game folder is, and how much data it carries.
///
/// 3 = executable plus a full set of archives; 2 = executable plus some archives; 1 = the
/// executable alone; 0 = not a game folder. The executable on its own is not enough: an
/// executable-only folder is a partial copy, and so is one whose archives are a fraction of the
/// real size.
fn game_dir_rank(dir: &Path) -> (u8, u64) {
    if !dir.join(GAME_EXE).is_file() {
        return (0, 0);
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (1, 0);
    };
    let mut archives = 0u64;
    let mut files = 0u32;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("rpf"))
        {
            continue;
        }
        files += 1;
        archives += entry.metadata().map(|meta| meta.len()).unwrap_or(0);
    }
    if files == 0 {
        (1, 0)
    } else if archives >= COMPLETE_BODY_BYTES {
        (3, archives)
    } else {
        (2, archives)
    }
}

/// The game folder, found rather than assumed: the saved choice first, then a folder named
/// `game` beside the launcher, then a bounded sweep of the fixed drives. Nothing about any
/// particular machine is built in.
fn find_game_dir(cfg: &Config) -> PathBuf {
    if let Some(dir) = cfg.game_dir.as_ref() {
        if game_dir_rank(dir).0 > 0 {
            return dir.clone();
        }
    }
    let beside = exe_dir().join("game");
    if game_dir_rank(&beside).0 > 0 {
        return beside;
    }
    if let Some(found) = scan_fixed_drives() {
        return found;
    }
    cfg.game_dir.clone().unwrap_or_default()
}

/// Directory names that never hold a game install; skipping them keeps the sweep short.
const SCAN_SKIP: &[&str] = &[
    "windows",
    "program files",
    "program files (x86)",
    "programdata",
    "$recycle.bin",
    "system volume information",
    "recovery",
    "perflogs",
    "appdata",
    "node_modules",
    ".git",
    "target",
    "intel",
    "amd",
    "nvidia",
];

unsafe fn fixed_drive_roots() -> Vec<String> {
    let mask = GetLogicalDrives();
    let mut out = Vec::new();
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let root = format!("{}:\\", (b'A' + i as u8) as char);
        let wide_root = wide(&root);
        if GetDriveTypeW(pcw(&wide_root)) == DRIVE_FIXED {
            out.push(root);
        }
    }
    out
}

/// Look for the title's executable under each fixed drive, at most three levels down. Each drive
/// gets its own budget of directories to open, and the drive Windows itself lives on is visited
/// last: a machine with a huge system drive must not stop the other drives from being searched.
/// The walk counts directories rather than entries, so a folder full of files cannot eat it.
fn scan_fixed_drives() -> Option<PathBuf> {
    let mut roots = unsafe { fixed_drive_roots() };
    let system_drive = std::env::var("SystemDrive").unwrap_or_default().to_ascii_uppercase();
    roots.sort_by_key(|root| root.to_ascii_uppercase().starts_with(&system_drive));
    let mut fallback: Option<(u64, PathBuf)> = None;
    for root in roots {
        let mut budget = 4000usize;
        if let Some(found) = scan_dir(Path::new(&root), 3, &mut budget, &mut fallback) {
            return Some(found);
        }
    }
    fallback.map(|(_, path)| path)
}

/// Returns a complete folder as soon as one is seen; anything less is remembered in `fallback`
/// (the largest data set wins) and the walk carries on.
fn scan_dir(
    dir: &Path,
    depth: usize,
    budget: &mut usize,
    fallback: &mut Option<(u64, PathBuf)>,
) -> Option<PathBuf> {
    if depth == 0 || *budget == 0 {
        return None;
    }
    *budget -= 1;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return None;
    };
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        if *budget == 0 {
            return None;
        }
        let Ok(kind) = entry.file_type() else { continue };
        if !kind.is_dir() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if SCAN_SKIP.contains(&name.as_str()) || name.starts_with('.') {
            continue;
        }
        let (score, archives) = game_dir_rank(&path);
        if score == 3 {
            // A complete installation ends the search.
            return Some(path);
        }
        if score > 0 && fallback.as_ref().is_none_or(|(best, _)| archives > *best) {
            *fallback = Some((archives, path.clone()));
        }
        subdirs.push(path);
    }
    for sub in subdirs {
        if let Some(found) = scan_dir(&sub, depth - 1, budget, fallback) {
            return Some(found);
        }
    }
    None
}

// ---------------------------------------------------------------- status line

fn set_status(msg: &str, error: bool) {
    // Take the handle and let the lock go before touching the control: SetWindowTextW sends
    // WM_CTLCOLORSTATIC back to this window, whose handler takes the same lock.
    let hwnd = {
        let s = st();
        s.status_hwnd
    };
    if hwnd == 0 {
        return;
    }
    unsafe {
        let text = if error {
            format!("[!] {msg}")
        } else {
            format!("[ ] {msg}")
        };
        set_text(hwnd as HWND, &text);
        let dc = GetDC(hwnd as HWND);
        if !dc.is_null() {
            SetTextColor(dc, if error { 0x0000_00C8 } else { 0x0010_1010 });
            ReleaseDC(hwnd as HWND, dc);
        }
        InvalidateRect(hwnd as HWND, std::ptr::null(), 1);
    }
}

// ---------------------------------------------------------------- victory.toml

fn write_toml(game_dir: &Path) -> std::io::Result<PathBuf> {
    let engine = st().engine_dir();
    std::fs::create_dir_all(&engine)?;
    let path = engine.join("victory.toml");
    let dir = game_dir.display().to_string().replace('\\', r"\\").replace('\'', r"\'");
    let body = format!(
        "# Written by ViceBox. Every path must live outside the engine folder.\n\
         [paths]\n\
         game_dir = '{dir}'\n\
         test_titles = []\n"
    );
    std::fs::write(&path, body)?;
    Ok(path)
}

// ---------------------------------------------------------------- launch

unsafe fn clear_env(name: &str) {
    let n = wide(name);
    SetEnvironmentVariableW(pcw(&n), std::ptr::null());
}

unsafe fn set_env(name: &str, value: Option<&str>) {
    let n = wide(name);
    match value {
        Some(v) => {
            let val = wide(v);
            SetEnvironmentVariableW(pcw(&n), pcw(&val));
        }
        None => {
            SetEnvironmentVariableW(pcw(&n), std::ptr::null());
        }
    }
}

/// One EmptyWorkingSet pass over every process we may touch; the game is started afterwards and
/// never touched again.
unsafe fn sweep_idle_memory() -> (u32, u32) {
    let mut pids = vec![0u32; 2048];
    let mut needed = 0u32;
    if EnumProcesses(pids.as_mut_ptr(), (pids.len() * 4) as u32, &mut needed) == 0 {
        return (0, 0);
    }
    let count = needed as usize / 4;
    let me = std::process::id();
    let (mut done, mut bytes_saved) = (0u32, 0u32);
    for &pid in &pids[..count.min(pids.len())] {
        if pid == 0 || pid == 4 || pid == me {
            continue;
        }
        let handle = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_SET_QUOTA, 0, pid);
        if handle.is_null() {
            continue;
        }
        if EmptyWorkingSet(handle) != 0 {
            done += 1;
            bytes_saved += 1;
        }
        CloseHandle(handle);
    }
    (done, bytes_saved)
}

struct ProcessResult {
    pid: u32,
}

unsafe fn spawn(engine: &Path, args: &str, console: bool) -> std::io::Result<ProcessResult> {
    let command = format!("\"{}\" {}", engine.display(), args);
    let mut cmd_utf16: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
    let app = wide(&engine.display().to_string());
    let cwd = engine
        .parent()
        .map(|p| wide(&p.display().to_string()))
        .unwrap_or_else(|| wide("."));
    let mut si: STARTUPINFOW = zeroed();
    si.cb = size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = zeroed();
    let flags = if console { CREATE_NEW_CONSOLE } else { 0 };
    let ok = CreateProcessW(
        pcw(&app),
        cmd_utf16.as_mut_ptr(),
        std::ptr::null(),
        std::ptr::null(),
        1,
        flags,
        std::ptr::null(),
        pcw(&cwd),
        &si,
        &mut pi,
    );
    if ok == 0 {
        return Err(std::io::Error::from_raw_os_error(GetLastError() as i32));
    }
    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
    Ok(ProcessResult { pid: pi.dwProcessId })
}

/// Measured on an RTX 5080: frames 1.7 ms shorter, and far fewer submissions refused. Nothing to
/// do with memory, so every tier gets it.
const TUNING_ENV: [(&str, &str); 1] = [("VICTORY_PLACED_FILL_REDIRECT", "1")];

/// What the engine's laptop profile asks for, and what the "save memory" tier passes on: levels
/// read on demand instead of through the file cache, files read past it, title buffers used in
/// place, and windows cut on 64 KiB with their tails.
///
/// It is deliberately NOT the default. On the 12 GB card measured here it cost the world load
/// 41% of its frames (3.5 fps against 5.9), because the profile it comes from was written for a
/// 6 GB laptop whose shortage is real. The tier that says it is short of memory gets it.
const SAVER_ENV: [(&str, &str); 5] = [
    ("VICTORY_DSTORAGE_IO", "direct"),
    ("VICTORY_INPLACE", "2"),
    ("VICTORY_WINDOW_KB", "64"),
    ("VICTORY_WINDOW_TAILS", "1"),
    ("VICTORY_LEVELS_ON_DEMAND", "1"),
];

fn apply_environment(
    env: &[(String, String)],
    windowed: bool,
    game_dir: &Path,
    book: bool,
    mouse: bool,
    framegen: bool,
    series_s: bool,
    phys_bytes: u64,
    save_memory: bool,
    dlss: bool,
) {
    unsafe {
        // Clear everything this launcher may have set before, so switching presets never merges
        // two of them.
        for name in MANAGED_ENV {
            clear_env(name);
        }
        for (key, value) in env {
            set_env(key, Some(value));
        }
        // Without this the title records no pipeline book and `warm` has nothing to do.
        if book {
            set_env(BOOK_ENV, Some("1"));
        }
        // The mouse turning the camera is off by default in the engine; the keyboard needs no
        // switch at all.
        //
        // Both kernels carry the same "mouse becomes the stand-in pad's right stick" sampler,
        // switched on by giving it a bindings file: that is the aiming this launcher wants, and it
        // covers WASD and the two buttons too. The newer kernel also has a native 1:1 hook that
        // reads the title's own look function; it is turned off here so both kernels aim the same
        // way and a switch means the same thing whichever kernel is chosen.
        let bindings = exe_dir().join("engine").join("bindings.ini");
        for (name, value) in mouse_env(mouse, bindings.is_file().then_some(bindings.as_path())) {
            set_env(name, value.as_deref());
        }
        if !windowed {
            set_env("VICTORY_FULLSCREEN", Some("1"));
        }
        // No VICTORY_PANEL: the numbers overlay is a diagnostics panel over the picture, and this
        // launcher is for playing. Give play.ps1 -Panel to get it back.
        // Series S renders at 1280x720 and hands the upscale to AMD's FSR, which needs AMD's
        // signed DLLs: ffx\ beside the executable. The engine reads their folder from
        // `VICTORY_FIDELITYFX_DIR` since November 2026 (it was `VICTORY_FFX_DIR` before, and the
        // old name is ignored now).
        let ffx = exe_dir().join("ffx");
        if ffx.is_dir() {
            let dir = ffx.display().to_string();
            // The upscaler's folder, and the frame generation's: the engine looks for the second
            // and falls back to the first, but naming it makes the failure mode obvious.
            set_env("VICTORY_FIDELITYFX_DIR", Some(&dir));
            set_env("VICTORY_FFX_FG_DIR", Some(&dir));
        }
        // Frame generation: a hard requirement of the engine, not a wish — it aborts the run when
        // the console is not Series S, so it is only asked for there.
        //
        // DLSS comes first when it is available: it is NVIDIA's own upscaler and frame generator,
        // reached through Streamline, and it only exists on an NVIDIA card with the files fetched.
        // Everything it needs is NVIDIA's, so the launcher looks for them rather than shipping them.
        let mut used_dlss = false;
        // What the engine's own F1 menu saved. Its `VICTORY_MENU_*` names are the engine
        // launcher's arguments rather than variables, so they are translated here the way
        // `victory play` translates them: without this a change made in the menu was overwritten
        // by the launcher's own choice and looked like it had never been saved.
        let saved_dlss = menu_setting("VICTORY_MENU_DLSS");
        let saved_fg = menu_setting("VICTORY_MENU_FRAMEGEN");
        let (dlss_off, dlss_mode, fg_on, fg_times) =
            dlss_choice(saved_dlss.as_deref(), saved_fg.as_deref(), framegen);
        // Series S only, like every upscaler the engine serves: asked for on Series X it aborts
        // the run rather than being ignored.
        if dlss && !dlss_off && gpu_is_nvidia() && series_s {
            if let Some(dir) = streamline_dir() {
                set_env("VICTORY_STREAMLINE_DIR", Some(&dir.display().to_string()));
                set_env("VICTORY_DLSS", Some("1"));
                set_env("VICTORY_DLSS_MODE", Some(&dlss_mode));
                if fg_on {
                    set_env("VICTORY_FRAMEGEN", Some("1"));
                    set_env("VICTORY_FRAMEGEN_X", Some(&fg_times.to_string()));
                    // Frame generation keeps 1.5 to 2 GB of the card, which the layer would
                    // otherwise spend on textures: leave it a fifth of the budget, as the
                    // engine's own launcher does.
                    set_env("VICTORY_TEXTURE_ROOM_PERCENT", Some("80"));
                }
                used_dlss = true;
            }
        }
        if !used_dlss && framegen && series_s {
            // In this kernel `VICTORY_FRAMEGEN` means DLSS Frame Generation; AMD's FSR 3 frame
            // generation has a switch of its own, and needs no NVIDIA files.
            set_env("VICTORY_FSR_FRAMEGEN", Some("1"));
        }


        // What the engine measured as a win everywhere, then what only the tier that says it is
        // short of memory asks for.
        for (key, value) in TUNING_ENV {
            set_env(key, Some(value));
        }
        if save_memory {
            for (key, value) in SAVER_ENV {
                set_env(key, Some(value));
            }
            if phys_bytes > 0 {
                let ram_mb = phys_bytes / (1024 * 1024);
                let ceiling = ram_mb.saturating_sub(11624).max(3072);
                set_env("VICTORY_WORKING_SET_MB", Some(&ceiling.to_string()));
            }
        }
        set_env("VICTORY_GAME_DIR", Some(&game_dir.display().to_string()));
        // The menu shows what these say, so they have to say what will actually run: `victory play`
        // exports them for the same reason. Without them every row read "not set" after a restart,
        // which looked like the menu had forgotten what was saved.
        set_env(
            "VICTORY_MENU_DLSS",
            Some(if used_dlss { dlss_mode.as_str() } else { "off" }),
        );
        set_env("VICTORY_MENU_FRAMEGEN", Some(&if fg_on && used_dlss { fg_times } else { 0 }.to_string()));
        set_env(
            "VICTORY_MENU_FG_TYPE",
            Some(&menu_setting("VICTORY_MENU_FG_TYPE").unwrap_or_else(|| "dlss".to_string())),
        );
        set_env("VICTORY_MENU_CONSOLE", Some(if series_s { "series-s" } else { "series-x" }));
        set_env(
            "VICTORY_MENU_FPS",
            Some(&menu_setting("VICTORY_MENU_FPS").unwrap_or_else(|| "1000".to_string())),
        );
        set_env(
            "VICTORY_MENU_S_RES",
            Some(&menu_setting("VICTORY_MENU_S_RES").unwrap_or_else(|| "720".to_string())),
        );
        // What the engine's own F1 menu saved goes over all of the above, exactly as `victory
        // play` puts it over its own settings: a change made in the menu is a change for the next
        // start, which is what the menu promises.
        for (key, value) in menu_env() {
            set_env(&key, Some(&value));
        }
        // The frame-rate cap the menu saved is a period in microseconds; 1000 in the menu is "no
        // cap at all".
        if let Some(fps) = menu_setting("VICTORY_MENU_FPS") {
            if let Ok(fps) = fps.trim().parse::<f64>() {
                if fps > 0.0 && fps < 1000.0 {
                    let period = (1_000_000.0 / fps).round() as u64;
                    set_env("VICTORY_FRAME_INTERVAL_US", Some(&period.to_string()));
                }
            }
        }
    }
}

fn launch_game() {
    // Snapshot, then let the lock go: set_status below takes it again.
    let (engine, game_exe, game_dir, kernel_release, series_s, clean_mem, windowed, env, preset, book, mouse, framegen, phys, save_memory, dlss) = {
        let s = st();
        (
            s.engine_exe(),
            s.game_exe(),
            s.game_dir.clone(),
            s.kernel_release,
            s.series_s,
            s.clean_mem,
            s.windowed,
            s.preset_env.clone(),
            s.preset,
            s.record_book,
            s.mouse,
            s.framegen,
            s.phys_bytes,
            s.preset.resolve(s.ram_tier) == Preset::Saver,
            s.dlss,
        )
    };
    if !engine.is_file() {
        set_status(&format!("缺少内核：{}", engine.display()), true);
        return;
    }
    if !game_exe.is_file() {
        set_status("还没设置游戏目录：请按「浏览…」选一个含 game_scarlett_master.exe 的文件夹", true);
        return;
    }
    if game_dir_rank(&game_dir).0 < 3 {
        set_status("这个游戏目录的 .rpf 数据不完整（残缺副本），启动会失败", true);
        return;
    }
    if let Err(e) = write_toml(&game_dir) {
        set_status(&format!("写 victory.toml 失败：{e}"), true);
        return;
    }
    // What the F1 menu saved about the console and DLSS wins over the launcher's own choice: the
    // menu is where the player changed it, and it says so on its own footer.
    let series_s = match menu_setting("VICTORY_MENU_CONSOLE").as_deref() {
        Some("series-x") => false,
        Some("series-s") => true,
        _ => series_s,
    };
    let dlss = dlss && !matches!(menu_setting("VICTORY_MENU_DLSS").as_deref(), Some("off"));
    // Without DLSS — every card that is not NVIDIA — the title's own FidelityFX does the
    // upscaling, and it only takes the Series S sizes: at Series X's output the title stops at
    // its first upscaling. So a card without DLSS is always started as Series S.
    let series_s = series_s || !gpu_is_nvidia();
    apply_environment(&env, windowed, &game_dir, book, mouse, framegen, series_s, phys, save_memory, dlss);
    let cleaned = if clean_mem {
        unsafe { sweep_idle_memory() }.0
    } else {
        0
    };
    let args = format!(
        "run \"{}\" --console {} --execute",
        game_exe.display(),
        if series_s { "series-s" } else { "series-x" }
    );
    match unsafe { spawn(&engine, &args, true) } {
        Ok(p) => set_status(
            &format!(
                "已启动 {}（pid {}）· {} · {} 档 · 已清理 {} 个进程的常驻集{}",
                if kernel_release { "release 内核" } else { "diag 内核" },
                p.pid,
                if series_s { "Series S" } else { "Series X" },
                preset_label(preset),
                cleaned,
                if gpu_is_nvidia() {
                    ""
                } else {
                    " · 非 N 卡：AMD 专用内核 + Series S；帧生成请在 AMD 驱动里开 AFMF 2"
                }
            ),
            false,
        ),
        Err(e) => set_status(&format!("启动失败：{e}"), true),
    }
}

fn preset_label(preset: Preset) -> &'static str {
    match preset {
        Preset::Auto => "自动",
        Preset::Saver => "最低配",
        Preset::Laptop => "笔记本",
        Preset::Mid => "中配",
        Preset::Desktop => "高配",
    }
}

fn run_tool(args: &str, label: &str) {
    let (engine, game_exe, game_dir, env, windowed, book, mouse, framegen, series_s, phys, save_memory, dlss) = {
        let s = st();
        (
            s.engine_exe(),
            s.game_exe(),
            s.game_dir.clone(),
            s.preset_env.clone(),
            s.windowed,
            s.record_book,
            s.mouse,
            s.framegen,
            s.series_s,
            s.phys_bytes,
            s.preset.resolve(s.ram_tier) == Preset::Saver,
            s.dlss,
        )
    };
    if !engine.is_file() {
        set_status(&format!("缺少内核：{}", engine.display()), true);
        return;
    }
    if !game_exe.is_file() {
        set_status("先设置游戏目录（含 game_scarlett_master.exe）", true);
        return;
    }
    if let Err(e) = write_toml(&game_dir) {
        set_status(&format!("写 victory.toml 失败：{e}"), true);
        return;
    }
    apply_environment(&env, windowed, &game_dir, book, mouse, framegen, series_s, phys, save_memory, dlss);
    match unsafe { spawn(&engine, args, true) } {
        Ok(p) => set_status(&format!("{label} 已开始（pid {}），进度见新开的控制台窗口", p.pid), false),
        Err(e) => set_status(&format!("{label} 启动失败：{e}"), true),
    }
}

/// Runs a program with its output written to a file, waits for it (up to `timeout_ms`) and returns
/// what it printed. Used to ask the engine a question before acting on the answer; redirection to a
/// file rather than a pipe keeps the Win32 side small.
unsafe fn capture(exe: &Path, args: &str, cwd: &Path, timeout_ms: u32) -> Option<String> {
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const CREATE_ALWAYS: u32 = 2;
    const OPEN_EXISTING: u32 = 3;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const WAIT_OBJECT_0: u32 = 0;

    let out_path = std::env::temp_dir().join(format!("vicebox-capture-{}.txt", std::process::id()));
    let out_w = wide(&out_path.display().to_string());
    // The handles must be inheritable, or the child is given ones it cannot write to and its
    // output goes nowhere.
    let mut sa: SECURITY_ATTRIBUTES = zeroed();
    sa.nLength = size_of::<SECURITY_ATTRIBUTES>() as u32;
    sa.bInheritHandle = 1;
    let out_file = CreateFileW(
        pcw(&out_w),
        GENERIC_WRITE,
        FILE_SHARE_READ,
        &sa,
        CREATE_ALWAYS,
        FILE_ATTRIBUTE_NORMAL,
        std::ptr::null_mut(),
    );
    if out_file == INVALID_HANDLE_VALUE {
        return None;
    }
    // The child is given a real stdin as well: a redirected stdout with a null stdin upsets some
    // programs, and this one has no console of its own to fall back on.
    let nul = wide("NUL");
    let in_file = CreateFileW(
        pcw(&nul),
        GENERIC_READ,
        FILE_SHARE_READ,
        &sa,
        OPEN_EXISTING,
        FILE_ATTRIBUTE_NORMAL,
        std::ptr::null_mut(),
    );

    let app = wide(&exe.display().to_string());
    let command = format!("\"{}\" {}", exe.display(), args);
    let mut cmd: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
    let cwd_w = wide(&cwd.display().to_string());
    let mut si: STARTUPINFOW = zeroed();
    si.cb = size_of::<STARTUPINFOW>() as u32;
    si.dwFlags = STARTF_USESTDHANDLES;
    si.hStdOutput = out_file;
    si.hStdError = out_file;
    si.hStdInput = in_file;
    let mut pi: PROCESS_INFORMATION = zeroed();
    let started = CreateProcessW(
        pcw(&app),
        cmd.as_mut_ptr(),
        std::ptr::null(),
        std::ptr::null(),
        1,
        CREATE_NO_WINDOW,
        std::ptr::null(),
        pcw(&cwd_w),
        &si,
        &mut pi,
    );
    let text = if started != 0 {
        if WaitForSingleObject(pi.hProcess, timeout_ms) != WAIT_OBJECT_0 {
            TerminateProcess(pi.hProcess, 1);
        }
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        std::fs::read_to_string(&out_path).ok()
    } else {
        None
    };
    CloseHandle(out_file);
    if in_file != INVALID_HANDLE_VALUE {
        CloseHandle(in_file);
    }
    let _ = std::fs::remove_file(&out_path);
    text
}

/// `N pipelines known, M made before (fingerprint), …`: what the engine says its pipeline book
/// holds. The first number is the whole book, the second what a previous `warm` finished.
fn parse_book(text: &str) -> Option<(usize, usize)> {
    let line = text.lines().find(|l| l.contains("pipelines known"))?;
    let known: usize = line.split_whitespace().next()?.parse().ok()?;
    let made = line
        .split(" made before")
        .next()
        .and_then(|head| head.rsplit([' ', ',']).find(|s| !s.is_empty()))
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    Some((known, made))
}

/// `warm` makes host pipelines ahead of a run, from the book of pipelines the title has created.
/// The book only exists once the title has run with recording on, so this asks the engine what the
/// book holds first (`--limit 0` makes nothing) and says so instead of starting a job that would
/// print "0 pipelines known" and exit.
fn warm_pipelines() {
    let (engine, engine_dir, game_exe, game_dir, env, windowed, book, mouse, framegen, series_s, phys, save_memory, dlss) = {
        let s = st();
        (
            s.engine_exe(),
            s.engine_dir(),
            s.game_exe(),
            s.game_dir.clone(),
            s.preset_env.clone(),
            s.windowed,
            s.record_book,
            s.mouse,
            s.framegen,
            s.series_s,
            s.phys_bytes,
            s.preset.resolve(s.ram_tier) == Preset::Saver,
            s.dlss,
        )
    };
    if !engine.is_file() {
        set_status(&format!("缺少内核：{}", engine.display()), true);
        return;
    }
    if !game_exe.is_file() {
        set_status("先设置游戏目录（含 game_scarlett_master.exe）", true);
        return;
    }
    if let Err(e) = write_toml(&game_dir) {
        set_status(&format!("写 victory.toml 失败：{e}"), true);
        return;
    }
    apply_environment(&env, windowed, &game_dir, book, mouse, framegen, series_s, phys, save_memory, dlss);

    set_status("正在询问引擎：账簿里有多少条管线…", false);
    let probe = unsafe { capture(&engine, "warm --used --limit 0", &engine_dir, 120_000) }
        .unwrap_or_default();
    match parse_book(&probe) {
        Some((0, _)) => {
            set_status(
                "账簿里 0 条管线，预热无事可做：勾选「记录管线账簿」后进游戏玩一次，再来预热",
                true,
            );
            return;
        }
        Some((known, made)) if made >= known => {
            set_status(
                &format!("账簿 {known} 条管线，已全部预热完成；换过驱动或内核后可用「重新预热」再跑"),
                false,
            );
            return;
        }
        Some((known, made)) => {
            set_status(
                &format!("账簿 {known} 条管线，已预热 {made} 条，开始预热其余…"),
                false,
            );
        }
        None => {
            set_status("引擎没有回报账簿状态，仍尝试开始预热（输出见控制台）", true);
        }
    }
    match unsafe { spawn(&engine, "warm --used", true) } {
        Ok(p) => set_status(
            &format!("管线预热已开始（pid {}），进度与用时见新开的控制台窗口", p.pid),
            false,
        ),
        Err(e) => set_status(&format!("管线预热启动失败：{e}"), true),
    }
}

fn backup_saves() -> std::io::Result<(usize, u64)> {
    let src = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join("victory")
        .join("data");
    if !src.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "没有找到 %LOCALAPPDATA%\\victory\\data",
        ));
    }
    let stamp = {
        let mut t: SYSTEMTIME = unsafe { zeroed() };
        unsafe { GetLocalTime(&mut t) };
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
        )
    };
    let base = std::env::current_exe()?;
    let dest = base
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("saves-backup")
        .join(stamp);
    let (mut files, mut bytes) = (0usize, 0u64);
    copy_tree(&src, &dest, &mut files, &mut bytes)?;
    Ok((files, bytes))
}

fn copy_tree(src: &Path, dest: &Path, files: &mut usize, bytes: &mut u64) -> std::io::Result<()> {
    std::fs::create_dir_all(dest)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let target = dest.join(entry.file_name());
        let meta = entry.metadata()?;
        if meta.is_dir() {
            copy_tree(&path, &target, files, bytes)?;
        } else if meta.is_file() {
            std::fs::copy(&path, &target)?;
            *files += 1;
            *bytes += meta.len();
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- small tools

/// Opens a page in whatever browser the machine uses.
fn open_url(url: &str) {
    let operation = wide("open");
    let target = wide(url);
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            pcw(&operation),
            pcw(&target),
            std::ptr::null(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        );
    }
}

/// The runtime files the title and the engine need, and whether each is there.
fn runtime_state() -> Vec<(&'static str, bool)> {
    let system32 = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("System32");
    [
        "vcruntime140.dll",
        "vcruntime140_1.dll",
        "msvcp140.dll",
        "d3d12.dll",
        "dxgi.dll",
    ]
    .into_iter()
    .map(|name| (name, system32.join(name).is_file()))
    .collect()
}

/// One click: say whether the runtimes are there, install the redistributable if it sits beside
/// the launcher, or open Microsoft's official page for it. Nothing is downloaded or run unseen.
fn repair_runtimes() {
    let state = runtime_state();
    let missing: Vec<&str> = state
        .iter()
        .filter(|(_, present)| !present)
        .map(|(name, _)| *name)
        .collect();
    if missing.is_empty() {
        set_status(
            "运行库检查通过：VC++ 2015-2022 x64 与 DirectX 12 组件都齐全，无需修复",
            false,
        );
        return;
    }
    // A redistributable copied next to the launcher is run in silence; that is the one case where
    // the launcher installs anything.
    let bundled = exe_dir().join("vc_redist.x64.exe");
    if bundled.is_file() {
        match unsafe { spawn(&bundled, "/install /quiet /norestart", false) } {
            Ok(p) => {
                set_status(
                    &format!(
                        "已在后台安装运行库（pid {}），完成后请重启 ViceBox；缺少的是 {}",
                        p.pid,
                        missing.join("、")
                    ),
                    false,
                );
                return;
            }
            Err(e) => {
                set_status(&format!("运行库安装程序启动失败：{e}"), true);
                return;
            }
        }
    }
    open_url("https://learn.microsoft.com/cpp/windows/latest-supported-vc-redist");
    set_status(
        &format!(
            "缺少 {}，已打开微软官方运行库下载页：下载 vc_redist.x64.exe 装完并重启即可",
            missing.join("、")
        ),
        true,
    );
}

/// What a supporter would ask for when the game misbehaves, in one block of text.
fn diagnostics_text() -> String {
    let s = st();
    let mut out = String::new();
    out.push_str("ViceBox 诊断信息\n");
    out.push_str(&format!("版本        : {}\n", TITLE));
    out.push_str(&format!("系统        : {}\n", os_name()));
    out.push_str(&format!("物理内存    : {}\n", fmt_gib(s.phys_bytes)));
    out.push_str(&format!(
        "提交上限    : {}（可用 {}）\n",
        fmt_gib(s.commit_limit),
        fmt_gib(s.commit_free)
    ));
    out.push_str(&format!("显卡        : {}\n", s.gpu_name));
    out.push_str(&format!("处理器      : {}\n", s.cpu_name));
    out.push_str(&format!(
        "核心/线程   : {} 核 / {} 线程\n",
        s.cpu_cores, s.logical_cores
    ));
    out.push_str(&format!(
        "评级        : 内存 {} · 显卡 {} · 处理器 {}\n",
        s.ram_tier.label(),
        s.gpu_tier.label(),
        s.cpu_tier.label()
    ));
    out.push_str(&format!(
        "预设        : {}（线程 {}/{}/{}）\n",
        preset_label(s.preset),
        preset_settings(s.preset.resolve(s.ram_tier), s.ram_tier, s.cpu_cores, s.vram_bytes)
            .threads
            .0,
        preset_settings(s.preset.resolve(s.ram_tier), s.ram_tier, s.cpu_cores, s.vram_bytes)
            .threads
            .1,
        preset_settings(s.preset.resolve(s.ram_tier), s.ram_tier, s.cpu_cores, s.vram_bytes)
            .threads
            .2
    ));
    out.push_str(&format!(
        "开关        : 账簿 {} · 鼠标 {} · 帧生成 {}\n",
        if s.record_book { "开" } else { "关" },
        if s.mouse { "开" } else { "关" },
        if s.framegen { "开" } else { "关" }
    ));
    out.push_str(&format!("游戏目录    : {}\n", s.game_dir.display()));
    let engine_dir = s.engine_dir();
    for exe in ["victory-release.exe", "victory-diag.exe"] {
        let path = engine_dir.join(exe);
        match std::fs::metadata(&path) {
            Ok(meta) => out.push_str(&format!(
                "内核        : {} {:.2} MB\n",
                exe,
                meta.len() as f64 / 1048576.0
            )),
            Err(_) => out.push_str(&format!("内核        : {exe} 缺失\n")),
        }
    }
    if let Some(book) = cache_book_summary() {
        out.push_str(&format!("管线账簿    : {book}\n"));
    }
    let missing: Vec<&str> = runtime_state()
        .into_iter()
        .filter(|(_, present)| !present)
        .map(|(name, _)| name)
        .collect();
    out.push_str(&format!(
        "运行库      : {}\n",
        if missing.is_empty() {
            "齐全".to_string()
        } else {
            format!("缺少 {}", missing.join("、"))
        }
    ));
    out
}

/// The title's cache folder sizes, when there is one.
fn cache_book_summary() -> Option<String> {
    let dir = std::env::var_os("LOCALAPPDATA")?
        .to_string_lossy()
        .to_string();
    let pipelines = PathBuf::from(dir).join("victory").join("cache").join("pipelines");
    let mut parts = Vec::new();
    for name in ["known-pipelines.bin", "known-shaders.bin", "host-pipelines.bin"] {
        if let Ok(meta) = std::fs::metadata(pipelines.join(name)) {
            parts.push(format!("{name} {:.1} MB", meta.len() as f64 / 1048576.0));
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

fn os_name() -> String {
    // The build number is enough to tell Windows 10 from 11, and costs no extra call.
    std::env::var("OS").unwrap_or_else(|_| "Windows".to_string())
}

/// Puts text on the clipboard.
fn clipboard_set(text: &str) -> bool {
    let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = units.len() * 2;
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return false;
        }
        let _ = EmptyClipboard();
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if handle.is_null() {
            CloseClipboard();
            return false;
        }
        let target = GlobalLock(handle);
        if target.is_null() {
            CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(units.as_ptr() as *const u8, target as *mut u8, bytes);
        let _ = GlobalUnlock(handle);
        let stored = SetClipboardData(CF_UNICODETEXT as u32, handle);
        CloseClipboard();
        !stored.is_null()
    }
}

/// The tool that turns "it doesn't work" into something that can be answered.
fn copy_diagnostics() {
    let text = diagnostics_text();
    if clipboard_set(&text) {
        set_status(
            "诊断信息已复制到剪贴板（内存/显卡/处理器/预设/内核/账簿/运行库），可直接粘贴发给我",
            false,
        );
    } else {
        set_status("复制到剪贴板失败（可能有别的程序占着剪贴板）", true);
    }
}

// ---------------------------------------------------------------- controls

unsafe fn control(
    parent: HWND,
    class: &str,
    text: &str,
    style: u32,
    ex_style: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: usize,
) -> HWND {
    let cls = wide(class);
    let txt = wide(text);
    let hwnd = CreateWindowExW(
        ex_style,
        pcw(&cls),
        pcw(&txt),
        WS_CHILD | WS_VISIBLE | style,
        x,
        y,
        w,
        h,
        parent,
        id as *mut c_void,
        GetModuleHandleW(std::ptr::null()),
        std::ptr::null(),
    );
    let font = gui_font();
    SendMessageW(hwnd, WM_SETFONT, font, 1);
    hwnd
}

unsafe fn build_controls(hwnd: HWND) {
    // Read what the window shows, then let the lock go: set_status takes it again and a
    // std::sync::Mutex is not re-entrant.
    let (
        phys,
        limit,
        commit_free,
        gpu,
        gpu_tier,
        cpu,
        cpu_tier,
        ram_tier,
        warn,
        dir,
        vram,
        cpu_cores,
        logical_cores,
        preset,
        kernel_release,
        series_s,
        windowed,
        clean_mem,
        record_book,
        mouse,
        framegen,
        dlss,
        kernel,
    ) = {
        let s = st();
        (
            s.phys_bytes,
            s.commit_limit,
            s.commit_free,
            s.gpu_name.clone(),
            s.gpu_tier,
            s.cpu_name.clone(),
            s.cpu_tier,
            s.ram_tier,
            s.warn,
            s.game_dir.display().to_string(),
            s.vram_bytes,
            s.cpu_cores,
            s.logical_cores,
            s.preset,
            s.kernel_release,
            s.series_s,
            s.windowed,
            s.clean_mem,
            s.record_book,
            s.mouse,
            s.framegen,
            s.dlss,
            s.kernel,
        )
    };
    // The game folder is searched for, never assumed; say so when it is still empty.
    let dir_text = if dir.is_empty() {
        "(未找到，请按「浏览…」选择)".to_string()
    } else {
        dir.clone()
    };

    // --- hardware self-check ------------------------------------------------
    control(hwnd, "BUTTON", "硬件自检（内存 / 显卡 / 处理器）", BS_GROUPBOX as u32, 0, 8, 8, 632, 116, 0);
    let phys_line = control(
        hwnd,
        "STATIC",
        &format!("物理内存： {} 【{}】", fmt_gib(phys), ram_tier.label()),
        0,
        0,
        20,
        26,
        430,
        15,
        ID_T_PHYS,
    );
    control(
        hwnd,
        "STATIC",
        &format!("提交上限： {}   可用： {}", fmt_gib(limit), fmt_gib(commit_free)),
        0,
        0,
        20,
        43,
        380,
        15,
        ID_T_COMMIT,
    );
    let gpu_line = control(
        hwnd,
        "STATIC",
        &format!("显卡： {} 【{}】", gpu, gpu_tier.label()),
        0,
        0,
        20,
        60,
        590,
        15,
        ID_T_GPU,
    );
    let cpu_line = control(
        hwnd,
        "STATIC",
        &format!("处理器： {} 【{}】", cpu, cpu_tier.label()),
        0,
        0,
        20,
        77,
        590,
        15,
        ID_T_CPU,
    );
    {
        let mut s = st();
        s.phys_hwnd = phys_line as isize;
        s.gpu_hwnd = gpu_line as isize;
        s.cpu_hwnd = cpu_line as isize;
        s.phys_color = ram_tier.color();
        s.gpu_color = gpu_tier.color();
        s.cpu_color = cpu_tier.color();
    }
    control(hwnd, "BUTTON", "打开虚拟内存设置", BS_OWNERDRAW as u32, 0, 500, 24, 126, 26, ID_FIX_PAGEFILE);
    let warn_text = if warn {
        "※ 提交上限不足 48 GB：游戏内存峰值 23–27 GB 会撞上限，请按右侧按钮把页文件调大"
    } else {
        "※ 提交上限充足（≥48 GB）：游戏内存峰值约 23–27 GB"
    };
    let warn_hwnd = control(hwnd, "STATIC", warn_text, 0, 0, 20, 94, 600, 15, ID_T_WARN);
    st().warn_hwnd = warn_hwnd as isize;

    // --- game folder and kernel --------------------------------------------
    control(hwnd, "BUTTON", "游戏目录与内核", BS_GROUPBOX as u32, 0, 8, 120, 632, 160, 0);
    control(hwnd, "STATIC", "游戏目录：", 0, 0, 20, 144, 70, 16, 0);
    control(
        hwnd,
        "EDIT",
        &dir_text,
        ES_AUTOHSCROLL as u32 | ES_READONLY as u32,
        WS_EX_CLIENTEDGE,
        92,
        140,
        430,
        22,
        ID_GAME_EDIT,
    );
    control(hwnd, "BUTTON", "浏览…", BS_OWNERDRAW as u32, 0, 530, 139, 96, 24, ID_BROWSE);

    control(hwnd, "BUTTON", "内核", BS_GROUPBOX as u32, 0, 20, 172, 296, 96, 0);
    control(
        hwnd,
        "BUTTON",
        "Release 省内存内核",
        BS_AUTORADIOBUTTON as u32 | WS_GROUP | WS_TABSTOP,
        0,
        34,
        192,
        250,
        18,
        ID_KERNEL_RELEASE,
    );
    control(hwnd, "BUTTON", "Diag 诊断内核", BS_AUTORADIOBUTTON as u32, 0, 34, 214, 250, 18, ID_KERNEL_DIAG);
    // Which engine: the current one, the older 11.28.3, or the AMD fork.
    control(hwnd, "STATIC", "版本：", 0, 0, 34, 238, 40, 16, 0);
    let kernel_combo = CreateWindowExW(
        0,
        pcw(&wide("COMBOBOX")),
        std::ptr::null(),
        WS_CHILD
            | WS_VISIBLE
            | WS_TABSTOP
            | WS_VSCROLL
            | CBS_DROPDOWNLIST as u32,
        78,
        236,
        222,
        160,
        hwnd,
        ID_KERNEL_VER as *mut c_void,
        GetModuleHandleW(std::ptr::null()),
        std::ptr::null(),
    );
    SendMessageW(kernel_combo, WM_SETFONT, gui_font(), 1);
    for choice in KernelChoice::ALL {
        let item = wide(choice.label());
        SendMessageW(kernel_combo, CB_ADDSTRING as u32, 0, item.as_ptr() as isize);
    }
    SendMessageW(kernel_combo, CB_SETCURSEL as u32, kernel.index() as usize, 0);
    control(hwnd, "BUTTON", "主机档", BS_GROUPBOX as u32, 0, 326, 172, 302, 96, 0);
    control(
        hwnd,
        "BUTTON",
        "Series S（720p，推荐）",
        BS_AUTORADIOBUTTON as u32 | WS_GROUP | WS_TABSTOP,
        0,
        340,
        192,
        270,
        18,
        ID_SERIES_S,
    );
    control(hwnd, "BUTTON", "Series X（原生分辨率）", BS_AUTORADIOBUTTON as u32, 0, 340, 214, 270, 18, ID_SERIES_X);
    control(
        hwnd,
        "BUTTON",
        "窗口模式（-Windowed，默认全屏）",
        BS_AUTOCHECKBOX as u32 | WS_GROUP | WS_TABSTOP,
        0,
        20,
        256,
        260,
        18,
        ID_WINDOWED,
    );

    // --- the performance preset ---------------------------------------------
    control(hwnd, "BUTTON", "性能预设与开关（按本机自检结果推导参数）", BS_GROUPBOX as u32, 0, 8, 288, 632, 232, 0);
    control(hwnd, "STATIC", "预设档位：", 0, 0, 20, 308, 66, 16, 0);
    let combo = CreateWindowExW(
        0,
        pcw(&wide("COMBOBOX")),
        std::ptr::null(),
        WS_CHILD
            | WS_VISIBLE
            | WS_TABSTOP
            | WS_VSCROLL
            | CBS_DROPDOWNLIST as u32,
        90,
        305,
        340,
        200,
        hwnd,
        ID_PRESET as *mut c_void,
        GetModuleHandleW(std::ptr::null()),
        std::ptr::null(),
    );
    SendMessageW(combo, WM_SETFONT, gui_font(), 1);
    for preset in Preset::ALL {
        let item = wide(preset.label());
        SendMessageW(combo, CB_ADDSTRING as u32, 0, item.as_ptr() as isize);
    }
    SendMessageW(combo, CB_SETCURSEL as u32, preset.id() as usize, 0);
    let preset_line = control(
        hwnd,
        "STATIC",
        &preset_summary(preset, ram_tier, cpu_cores, vram),
        0,
        0,
        20,
        336,
        610,
        15,
        ID_T_PRESET,
    );
    control(
        hwnd,
        "STATIC",
        &preset_note(preset, ram_tier, cpu_cores, logical_cores, vram),
        0,
        0,
        20,
        354,
        610,
        14,
        ID_T_NOTE,
    );
    control(
        hwnd,
        "BUTTON",
        "启动前清理后台闲置内存",
        BS_AUTOCHECKBOX as u32 | WS_GROUP | WS_TABSTOP,
        0,
        20,
        376,
        460,
        18,
        ID_CLEAN_MEM,
    );
    control(
        hwnd,
        "BUTTON",
        "记录管线账簿（管线预热的前提，进游戏时记录一次）",
        BS_AUTOCHECKBOX as u32 | WS_GROUP | WS_TABSTOP,
        0,
        20,
        396,
        460,
        18,
        ID_BOOK,
    );
    control(
        hwnd,
        "BUTTON",
        "鼠标视角（鼠标转镜头，左键开火 / 右键瞄准）",
        BS_AUTOCHECKBOX as u32 | WS_GROUP | WS_TABSTOP,
        0,
        20,
        416,
        460,
        18,
        ID_MOUSE,
    );
    control(
        hwnd,
        "STATIC",
        KEYS_HINT,
        0,
        0,
        20,
        436,
        610,
        14,
        ID_T_KEYS,
    );
    control(
        hwnd,
        "BUTTON",
        "FSR 帧生成（暂时无法使用，需等待后续版本修复或更新，N卡可用下方DLSS）",
        BS_AUTOCHECKBOX as u32 | WS_GROUP | WS_TABSTOP,
        0,
        20,
        454,
        610,
        18,
        ID_FRAMEGEN,
    );
    // DLSS is offered only where the card can run it: it is NVIDIA's, and the switch would do
    // nothing on anything else.
    let dlss_label = if gpu_is_nvidia() {
        if streamline_dir().is_some() {
            "DLSS 超分 + 帧生成（NVIDIA，已就绪）"
        } else {
            "DLSS 超分 + 帧生成（NVIDIA，缺组件，按「一键接入 DLSS」下载）"
        }
    } else {
        "DLSS（仅 NVIDIA 显卡可用，本机不是）"
    };
    let dlss_box = control(
        hwnd,
        "BUTTON",
        dlss_label,
        BS_AUTOCHECKBOX as u32 | WS_GROUP | WS_TABSTOP,
        0,
        20,
        474,
        460,
        18,
        ID_DLSS,
    );
    // (A disabled checkbox would say less than the label above it does.)
    let _ = dlss_box;

    // --- actions ------------------------------------------------------------
    control(hwnd, "BUTTON", "启动游戏", BS_OWNERDRAW as u32 | BS_DEFPUSHBUTTON as u32, 0, 8, 528, 120, 28, ID_LAUNCH);
    control(hwnd, "BUTTON", "管线预热 warm --used", BS_OWNERDRAW as u32, 0, 134, 528, 150, 28, ID_WARM);
    control(hwnd, "BUTTON", "全量扫描 shaders", BS_OWNERDRAW as u32, 0, 290, 528, 132, 28, ID_SHADERS);
    control(hwnd, "BUTTON", "备份存档", BS_OWNERDRAW as u32, 0, 428, 528, 100, 28, ID_BACKUP);
    control(hwnd, "BUTTON", "打开引擎目录", BS_OWNERDRAW as u32, 0, 534, 528, 106, 28, ID_OPEN_ENGINE);

    // --- the two small tools ------------------------------------------------
    control(hwnd, "BUTTON", "一键修复运行库", BS_OWNERDRAW as u32, 0, 8, 562, 132, 26, ID_REPAIR_RUNTIMES);
    control(hwnd, "BUTTON", "复制诊断信息", BS_OWNERDRAW as u32, 0, 146, 562, 132, 26, ID_DIAGNOSTICS);
    control(hwnd, "BUTTON", "F1 菜单中文对照", BS_OWNERDRAW as u32, 0, 284, 562, 150, 26, ID_F1_DOC);

    // --- beginner guidance ---------------------------------------------------
    let guide = if phys > 0 && phys <= 16 * (1u64 << 30) {
        format!(
            "新手提示：本机内存 {} 属于 ≤16GB —— 建议把虚拟内存设为「最小 32768 MB / 最大 49152 MB」",
            fmt_gib(phys)
        )
    } else {
        "新手提示：内存够用；若加载世界时闪退，先把虚拟内存提交上限调到 48 GB 以上".to_string()
    };
    control(hwnd, "STATIC", &guide, 0, 0, 20, 594, 610, 14, ID_T_GUIDE);

    // --- status bar ---------------------------------------------------------
    let status = control(
        hwnd,
        "STATIC",
        "[ ] 就绪 · 设置游戏目录后按「启动游戏」",
        SS_LEFT as u32,
        WS_EX_CLIENTEDGE,
        8,
        612,
        632,
        24,
        ID_STATUS,
    );
    st().status_hwnd = status as isize;

    // --- the author, as links -----------------------------------------------
    control(hwnd, "BUTTON", "Swimmer 的 B 站主页", BS_OWNERDRAW as u32, 0, 20, 642, 150, 16, ID_LINK_BILI);
    control(hwnd, "BUTTON", "GitHub 仓库", BS_OWNERDRAW as u32, 0, 182, 642, 120, 16, ID_LINK_GITHUB);
    control(hwnd, "STATIC", FOOTER_PRODUCT, SS_LEFT as u32, 0, 320, 642, 320, 14, 0);
    let copy_line = control(
        hwnd,
        "STATIC",
        FOOTER_LICENSE,
        SS_LEFT as u32,
        0,
        20,
        658,
        620,
        14,
        ID_T_COPY,
    );
    st().copy_hwnd = copy_line as isize;

    // Set the initial states.
    SendMessageW(
        GetDlgItem(
            hwnd,
            if kernel_release {
                ID_KERNEL_RELEASE as i32
            } else {
                ID_KERNEL_DIAG as i32
            },
        ),
        BM_SETCHECK as u32,
        BST_CHECKED,
        0,
    );
    SendMessageW(
        GetDlgItem(hwnd, if series_s { ID_SERIES_S as i32 } else { ID_SERIES_X as i32 }),
        BM_SETCHECK as u32,
        BST_CHECKED,
        0,
    );
    SendMessageW(
        GetDlgItem(hwnd, ID_WINDOWED as i32),
        BM_SETCHECK as u32,
        if windowed { BST_CHECKED } else { 0 },
        0,
    );
    SendMessageW(
        GetDlgItem(hwnd, ID_CLEAN_MEM as i32),
        BM_SETCHECK as u32,
        if clean_mem { BST_CHECKED } else { 0 },
        0,
    );
    SendMessageW(
        GetDlgItem(hwnd, ID_BOOK as i32),
        BM_SETCHECK as u32,
        if record_book { BST_CHECKED } else { 0 },
        0,
    );
    SendMessageW(
        GetDlgItem(hwnd, ID_MOUSE as i32),
        BM_SETCHECK as u32,
        if mouse { BST_CHECKED } else { 0 },
        0,
    );
    SendMessageW(
        GetDlgItem(hwnd, ID_FRAMEGEN as i32),
        BM_SETCHECK as u32,
        if framegen { BST_CHECKED } else { 0 },
        0,
    );
    SendMessageW(
        GetDlgItem(hwnd, ID_DLSS as i32),
        BM_SETCHECK as u32,
        if dlss { BST_CHECKED } else { 0 },
        0,
    );

    let _ = preset_line;

    if warn {
        set_status(
            "警告：提交上限 < 48 GB —— 请按「打开虚拟内存设置」，把虚拟内存设为 最小 32768 MB / 最大 49152 MB",
            true,
        );
    } else {
        set_status(
            &format!(
                "自检完成：内存 {} · 显卡 {} · 处理器 {} · 提交上限 {}",
                ram_tier.label(),
                gpu_tier.label(),
                cpu_tier.label(),
                fmt_gib(limit)
            ),
            false,
        );
    }
}

/// Draws a push button the way Windows 95 did: the 1995 grey face (Windows 11 would paint the
/// button 240,240,240, which is nothing like the 192 background it sits on), a raised two-pixel
/// border, sunken while held, and the label centred.
///
/// The author's links are drawn by the same function but as what they are: blue underlined text
/// on the dialog's own face, with no frame around them.
unsafe fn draw_button(dis: &DRAWITEMSTRUCT) {
    let dc = dis.hDC;
    let mut rect = dis.rcItem;
    let pressed = dis.itemState & ODS_SELECTED != 0;
    let disabled = dis.itemState & ODS_DISABLED != 0;
    let link = dis.CtlID == ID_LINK_BILI as u32 || dis.CtlID == ID_LINK_GITHUB as u32;

    if !link {
        FillRect(dc, &rect, face_brush() as _);
        DrawEdge(
            dc,
            &mut rect,
            if pressed { EDGE_SUNKEN } else { EDGE_RAISED },
            BF_RECT | BF_ADJUST,
        );
    }

    let mut label = get_text(dis.hwndItem);
    if label.is_empty() {
        return;
    }
    let mut units: Vec<u16> = label.encode_utf16().collect();
    SetBkMode(dc, TRANSPARENT as i32);

    if link {
        // Where the text lands, so the rule under it is exactly as wide as the words.
        let mut extent = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        DrawTextW(
            dc,
            units.as_mut_ptr(),
            units.len() as i32,
            &mut extent,
            DT_CENTER | DT_SINGLELINE | DT_CALCRECT,
        );
        let text_w = extent.right - extent.left;
        let text_h = extent.bottom - extent.top;
        let x = rect.left + (rect.right - rect.left - text_w) / 2;
        let y = rect.top + (rect.bottom - rect.top - text_h) / 2;
        SetTextColor(dc, 0x00C8_0000); // COLORREF 0x00BBGGRR: a deep blue
        let mut place = RECT {
            left: x,
            top: y,
            right: x + text_w,
            bottom: y + text_h,
        };
        DrawTextW(
            dc,
            units.as_mut_ptr(),
            units.len() as i32,
            &mut place,
            DT_LEFT | DT_TOP | DT_SINGLELINE,
        );
        if !disabled {
            let rule = RECT {
                left: x,
                top: y + text_h - 1,
                right: x + text_w,
                bottom: y + text_h,
            };
            FillRect(dc, &rule, link_brush() as _);
        }
        label.clear();
        return;
    }

    SetTextColor(dc, if disabled { 0x0080_8080 } else { 0x0000_0000 });
    if pressed {
        // The label moves with the button, as it always has.
        rect.left += 1;
        rect.top += 1;
    }
    DrawTextW(
        dc,
        units.as_mut_ptr(),
        units.len() as i32,
        &mut rect,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );
    label.clear();
}

unsafe fn browse_folder(hwnd: HWND) -> Option<PathBuf> {
    // COM is initialized here, on first use, not at startup: the shell dialogs are the only
    // thing in this program that needs it, and loading the COM runtime costs resident memory.
    static COM: OnceLock<()> = OnceLock::new();
    COM.get_or_init(|| unsafe {
        let _ = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
    });
    let mut display = [0u16; 260];
    let title = wide("选择游戏目录（含 game_scarlett_master.exe）");
    let mut bi: BROWSEINFOW = zeroed();
    bi.hwndOwner = hwnd;
    bi.pszDisplayName = display.as_mut_ptr();
    bi.lpszTitle = pcw(&title);
    bi.ulFlags = BIF_RETURNONLYFSDIRS;
    let pidl = SHBrowseForFolderW(&bi);
    if pidl.is_null() {
        return None;
    }
    let mut path = [0u16; 260];
    let ok = SHGetPathFromIDListW(pidl as *const _, path.as_mut_ptr());
    co_task_mem_free(pidl as *mut c_void);
    if ok == 0 {
        return None;
    }
    Some(PathBuf::from(text_of(&path)))
}

// SHBrowseForFolderW hands back an ITEMIDLIST allocated with the shell's allocator.
unsafe fn co_task_mem_free(p: *mut c_void) {
    let ole = wide("ole32.dll");
    let m = LoadLibraryW(pcw(&ole));
    if m.is_null() {
        return;
    }
    if let Some(f) = GetProcAddress(m, c"CoTaskMemFree".as_ptr() as *const u8) {
        let free: unsafe extern "system" fn(*mut c_void) = std::mem::transmute(f);
        free(p);
    }
    FreeLibrary(m);
}

// ---------------------------------------------------------------- window procedure

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => 0,
        WM_CTLCOLORSTATIC => {
            let dc = w as HDC;
            SetBkMode(dc, TRANSPARENT as i32);
            let s = st();
            if l as isize == s.phys_hwnd {
                SetTextColor(dc, s.phys_color);
            } else if l as isize == s.gpu_hwnd {
                SetTextColor(dc, s.gpu_color);
            } else if l as isize == s.cpu_hwnd {
                SetTextColor(dc, s.cpu_color);
            } else if l as isize == s.warn_hwnd && s.warn {
                SetTextColor(dc, 0x0000_00C8); // red
            } else if l as isize == s.status_hwnd {
                SetTextColor(dc, 0x0030_3030);
            } else if l as isize == s.copy_hwnd {
                SetTextColor(dc, 0x0050_5050); // the author's line, a little quieter
            } else {
                SetTextColor(dc, 0x0000_0000);
            }
            drop(s);
            face_brush() as LRESULT
        }
        WM_DRAWITEM => {
            let dis = &*(l as *const DRAWITEMSTRUCT);
            draw_button(dis);
            1
        }
        WM_CTLCOLORBTN => face_brush() as LRESULT,
        WM_SETCURSOR => {
            // A hand over the author's links, the way a link behaves everywhere else.
            let under = l as HWND;
            let is_link = under == GetDlgItem(hwnd, ID_LINK_BILI as i32)
                || under == GetDlgItem(hwnd, ID_LINK_GITHUB as i32);
            if is_link {
                // IDC_HAND, the one cursor whose number is stable across versions.
                SetCursor(LoadCursorW(std::ptr::null_mut(), 32649 as *const u16));
                1
            } else {
                DefWindowProcW(hwnd, msg, w, l)
            }
        }
        WM_COMMAND => {
            let id = (w & 0xFFFF) as usize;
            match id {
                ID_BROWSE => {
                    if let Some(dir) = browse_folder(hwnd) {
                        let (text, score) = {
                            let mut s = st();
                            s.game_dir = dir;
                            let score = game_dir_rank(&s.game_dir).0;
                            save_config(&s);
                            (s.game_dir.display().to_string(), score)
                        };
                        set_text(GetDlgItem(hwnd, ID_GAME_EDIT as i32), &text);
                        match score {
                            3 => {
                                let _ = write_toml(Path::new(&text));
                                set_status("游戏目录已记住（ViceBox.ini），victory.toml 已更新", false);
                            }
                            2 => set_status(
                                "这个目录有 game_scarlett_master.exe，但 .rpf 数据量偏小，可能是残缺副本",
                                true,
                            ),
                            1 => set_status(
                                "这个目录只有 game_scarlett_master.exe，没有任何 .rpf 数据文件",
                                true,
                            ),
                            _ => set_status("这个目录里没有 game_scarlett_master.exe，换一个试试", true),
                        }
                    }
                }
                ID_FIX_PAGEFILE => {
                    let mut si: STARTUPINFOW = zeroed();
                    si.cb = size_of::<STARTUPINFOW>() as u32;
                    let mut pi: PROCESS_INFORMATION = zeroed();
                    let mut cmd: Vec<u16> = "control.exe sysdm.cpl,,3"
                        .encode_utf16()
                        .chain(std::iter::once(0))
                        .collect();
                    let ok = CreateProcessW(
                        std::ptr::null(),
                        cmd.as_mut_ptr(),
                        std::ptr::null(),
                        std::ptr::null(),
                        1,
                        0,
                        std::ptr::null(),
                        std::ptr::null(),
                        &si,
                        &mut pi,
                    );
                    if ok != 0 {
                        CloseHandle(pi.hThread);
                        CloseHandle(pi.hProcess);
                        set_status("已打开「系统属性 → 高级 → 性能 → 虚拟内存」", false);
                    } else {
                        set_status("打不开 sysdm.cpl", true);
                    }
                }
                ID_KERNEL_RELEASE | ID_KERNEL_DIAG => {
                    {
                        let mut s = st();
                        s.kernel_release = id == ID_KERNEL_RELEASE;
                        save_config(&s);
                    }
                    set_status(
                        if id == ID_KERNEL_RELEASE { "内核：release（省内存）" } else { "内核：diag（详细日志）" },
                        false,
                    );
                }
                ID_SERIES_S | ID_SERIES_X => {
                    {
                        let mut s = st();
                        s.series_s = id == ID_SERIES_S;
                        save_config(&s);
                    }
                    set_status(
                        if id == ID_SERIES_S { "主机档：Series S（720p）" } else { "主机档：Series X（原生分辨率，更吃显存）" },
                        false,
                    );
                }
                ID_WINDOWED => {
                    {
                        let checked = SendMessageW(GetDlgItem(hwnd, ID_WINDOWED as i32), BM_GETCHECK as u32, 0, 0) as usize;
                        let mut s = st();
                        s.windowed = checked == BST_CHECKED as usize;
                        save_config(&s);
                    }
                }
                ID_PRESET => {
                    let code = ((w >> 16) & 0xFFFF) as u32;
                    if code == CBN_SELCHANGE {
                        let combo = GetDlgItem(hwnd, ID_PRESET as i32);
                        let sel = SendMessageW(combo, CB_GETCURSEL as u32, 0, 0);
                        if sel >= 0 {
                            let preset = Preset::from_id(sel as usize);
                            let (ram_tier, cores, logical, vram) = {
                                let s = st();
                                (s.ram_tier, s.cpu_cores, s.logical_cores, s.vram_bytes)
                            };
                            let settings = preset_settings(preset, ram_tier, cores, vram);
                            {
                                let mut s = st();
                                s.preset = preset;
                                // A preset carries its console with it; the radios can still
                                // override it afterwards.
                                s.series_s = settings.series_s;
                                s.refresh_env();
                                save_config(&s);
                            }
                            SendMessageW(
                                GetDlgItem(
                                    hwnd,
                                    if settings.series_s { ID_SERIES_S as i32 } else { ID_SERIES_X as i32 },
                                ),
                                BM_SETCHECK as u32,
                                BST_CHECKED,
                                0,
                            );
                            set_text(
                                GetDlgItem(hwnd, ID_T_PRESET as i32),
                                &preset_summary(preset, ram_tier, cores, vram),
                            );
                            set_text(
                                GetDlgItem(hwnd, ID_T_NOTE as i32),
                                &preset_note(preset, ram_tier, cores, logical, vram),
                            );
                            set_status(
                                &format!(
                                    "预设已切换：{}（线程 {}/{}/{} · 显存预算 {}/{} MB）",
                                    preset_label(preset.resolve(ram_tier)),
                                    settings.threads.0,
                                    settings.threads.1,
                                    settings.threads.2,
                                    settings.budgets.0,
                                    settings.budgets.1
                                ),
                                false,
                            );
                        }
                    }
                }
                ID_CLEAN_MEM => {
                    let checked = SendMessageW(GetDlgItem(hwnd, ID_CLEAN_MEM as i32), BM_GETCHECK as u32, 0, 0) as usize;
                    let mut s = st();
                    s.clean_mem = checked == BST_CHECKED as usize;
                    save_config(&s);
                }
                ID_BOOK => {
                    let checked = SendMessageW(GetDlgItem(hwnd, ID_BOOK as i32), BM_GETCHECK as u32, 0, 0) as usize;
                    let on = checked == BST_CHECKED as usize;
                    {
                        let mut s = st();
                        s.record_book = on;
                        save_config(&s);
                    }
                    set_status(
                        if on {
                            "会记录管线账簿：进游戏时把用到的管线写进缓存，之后「管线预热」才有事可做"
                        } else {
                            "不再记录管线账簿：已记录的账簿仍在，管线预热会继续用它"
                        },
                        false,
                    );
                }
                ID_MOUSE => {
                    let checked = SendMessageW(GetDlgItem(hwnd, ID_MOUSE as i32), BM_GETCHECK as u32, 0, 0) as usize;
                    let on = checked == BST_CHECKED as usize;
                    {
                        let mut s = st();
                        s.mouse = on;
                        save_config(&s);
                    }
                    set_status(
                        if on {
                            "鼠标视角已开：鼠标转镜头，左键开火、右键瞄准；灵敏度用 VICTORY_MOUSE_SENS 调"
                        } else {
                            "鼠标视角已关：只用手柄和键盘（WASD / IJKL / Z C / Q E）"
                        },
                        false,
                    );
                }
                ID_FRAMEGEN => {
                    let checked = SendMessageW(GetDlgItem(hwnd, ID_FRAMEGEN as i32), BM_GETCHECK as u32, 0, 0) as usize;
                    let on = checked == BST_CHECKED as usize;
                    let series_s = { st().series_s };
                    {
                        let mut s = st();
                        s.framegen = on;
                        if on {
                            // The two are alternatives, not additions: DLSS carries its own frame
                            // generation, and leaving both on would only hide which one ran.
                            s.dlss = false;
                        }
                        save_config(&s);
                    }
                    if on {
                        SendMessageW(
                            GetDlgItem(hwnd, ID_DLSS as i32),
                            BM_SETCHECK as u32,
                            0usize,
                            0,
                        );
                    }
                    if !on {
                        set_status("FSR 帧生成已关：只渲染原始帧，显卡压力最小", false);
                    } else if series_s {
                        set_status(
                            "FSR 帧生成已开：Series S 下会额外生成一帧，呈现帧率约翻倍（需要 ffx\\ 里的帧生成 DLL）",
                            false,
                        );
                    } else {
                        set_status(
                            "FSR 帧生成只有 Series S 支持；当前是 Series X，启动时不会启用（引擎会拒绝）",
                            true,
                        );
                    }
                }
                ID_REPAIR_RUNTIMES => repair_runtimes(),
                ID_DLSS => {
                    let checked =
                        SendMessageW(GetDlgItem(hwnd, ID_DLSS as i32), BM_GETCHECK as u32, 0, 0) as usize;
                    let on = checked == BST_CHECKED as usize;
                    {
                        let mut s = st();
                        s.dlss = on;
                        if on {
                            // DLSS brings its own frame generation; the FSR switch would only
                            // be a second, conflicting answer.
                            s.framegen = false;
                        }
                        save_config(&s);
                    }
                    if on {
                        SendMessageW(
                            GetDlgItem(hwnd, ID_FRAMEGEN as i32),
                            BM_SETCHECK as u32,
                            0usize,
                            0,
                        );
                    }
                    if !on {
                        set_status("DLSS 已关：改用引擎自身的放大与 FSR 帧生成", false);
                    } else if !gpu_is_nvidia() {
                        set_status("DLSS 只能在 NVIDIA 显卡上使用", true);
                    } else if streamline_dir().is_none() {
                        set_status(
                            "已勾选 DLSS，但缺少 NVIDIA 组件（Streamline）：把 streamline 文件夹放到 engine\\streamline 即可",
                            true,
                        );
                    } else {
                        set_status(
                            "DLSS 已开：超分质量档 + 帧生成，经 NVIDIA Streamline 调用（Studio 驱动需 550 以上）",
                            false,
                        );
                    }
                }
                ID_KERNEL_VER => {
                    let code = ((w >> 16) & 0xFFFF) as u32;
                    if code == CBN_SELCHANGE {
                        let combo = GetDlgItem(hwnd, ID_KERNEL_VER as i32);
                        let sel = SendMessageW(combo, CB_GETCURSEL as u32, 0, 0);
                        if sel >= 0 {
                            let choice = KernelChoice::ALL
                                .get(sel as usize)
                                .copied()
                                .unwrap_or(KernelChoice::Current);
                            {
                                let mut s = st();
                                s.kernel = choice;
                                save_config(&s);
                            }
                            let note = match choice {
                                KernelChoice::Amd => "已切到 AMD 专用内核（Copperframe）：A 卡推荐，下次启动生效",
                                KernelChoice::Old => "已切到旧版内核 11.28.3：更稳、内存占用更低，下次启动生效",
                                KernelChoice::Current => "已切到 11.29.1 当前内核：功能最新，下次启动生效",
                            };
                            set_status(note, false);
                        }
                    }
                }
                ID_DIAGNOSTICS => copy_diagnostics(),
                ID_F1_DOC => {
                    // The engine's F1 menu is drawn with its own 5x7 ASCII font, so it cannot show
                    // Chinese; this opens the translation beside it instead.
                    let doc = exe_dir().join("F1菜单中文对照.txt");
                    if doc.is_file() {
                        let operation = wide("open");
                        let target = wide(&doc.display().to_string());
                        unsafe {
                            ShellExecuteW(
                                std::ptr::null_mut(),
                                pcw(&operation),
                                pcw(&target),
                                std::ptr::null(),
                                std::ptr::null(),
                                1,
                            );
                        }
                        set_status("已打开 F1 菜单中文对照（F1菜单中文对照.txt）", false);
                    } else {
                        set_status("缺少 F1菜单中文对照.txt", true);
                    }
                },
                ID_LINK_BILI => open_url(LINK_BILI),
                ID_LINK_GITHUB => open_url(LINK_GITHUB),
                ID_LAUNCH => launch_game(),
                ID_WARM => warm_pipelines(),
                ID_SHADERS => run_tool("shaders", "全量扫描"),
                ID_BACKUP => match backup_saves() {
                    Ok((files, bytes)) => set_status(
                        &format!("存档已备份：{files} 个文件，{:.1} MB，见 saves-backup\\", bytes as f64 / 1048576.0),
                        false,
                    ),
                    Err(e) => set_status(&format!("备份失败：{e}"), true),
                },
                ID_OPEN_ENGINE => {
                    let engine = st().engine_dir();
                    let _ = std::fs::create_dir_all(&engine);
                    let mut cmd: Vec<u16> = format!("explorer.exe \"{}\"", engine.display())
                        .encode_utf16()
                        .chain(std::iter::once(0))
                        .collect();
                    let mut si: STARTUPINFOW = zeroed();
                    si.cb = size_of::<STARTUPINFOW>() as u32;
                    let mut pi: PROCESS_INFORMATION = zeroed();
                    if CreateProcessW(
                        std::ptr::null(),
                        cmd.as_mut_ptr(),
                        std::ptr::null(),
                        std::ptr::null(),
                        1,
                        0,
                        std::ptr::null(),
                        std::ptr::null(),
                        &si,
                        &mut pi,
                    ) != 0
                    {
                        CloseHandle(pi.hThread);
                        CloseHandle(pi.hProcess);
                    }
                }
                _ => {}
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_TIMER => {
            if w == 1 {
                // Once after the first paint, then every ten seconds for as long as the launcher
                // sits there: a launcher that is not being used has no business holding pages the
                // game could be using. Painting them back in costs nothing when idle.
                EmptyWorkingSet(GetCurrentProcess());
            }
            0
        }
        WM_DISPLAYCHANGE => {
            // A full-screen game changed the mode; put the launcher back where it belongs.
            if let Some(&(w, h)) = DESIRED_SIZE.get() {
                let sw = GetSystemMetrics(SM_CXSCREEN);
                let sh = GetSystemMetrics(SM_CYSCREEN);
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    (sw - w) / 2,
                    (sh - h) / 2,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

// ---------------------------------------------------------------- entry point

fn main() {
    unsafe {
        // COM is initialized on first use (see browse_folder), not here.
        // Probe once, before the window exists.
        {
            let _probe = st();
        }
        // victory.toml is written next to the engine at startup too, so the maintenance commands
        // (shaders / warm) work the first time without pressing anything.
        {
            let dir = st().game_dir.clone();
            if dir.join("game_scarlett_master.exe").is_file() {
                let _ = write_toml(&dir);
            }
        }
        let class_name = wide("ViceBoxWindow");
        let instance = GetModuleHandleW(std::ptr::null());
        let mut wc: WNDCLASSW = zeroed();
        wc.style = CS_HREDRAW | CS_VREDRAW;
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = instance;
        wc.hCursor = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
        wc.hbrBackground = face_brush() as _;
        wc.lpszClassName = pcw(&class_name);
        if RegisterClassW(&wc) == 0 {
            return;
        }

        let mut rect = RECT { left: 0, top: 0, right: CLIENT_W, bottom: CLIENT_H };
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        AdjustWindowRectEx(&mut rect, style, 0, 0);
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        let _ = DESIRED_SIZE.set((w, h));
        let screen_w = GetSystemMetrics(SM_CXSCREEN);
        let screen_h = GetSystemMetrics(SM_CYSCREEN);
        let title = wide(TITLE);
        let hwnd = CreateWindowExW(
            0,
            pcw(&class_name),
            pcw(&title),
            style,
            (screen_w - w) / 2,
            (screen_h - h) / 2,
            w,
            h,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return;
        }
        st().hwnd = hwnd as isize;
        build_controls(hwnd);
        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);
        // The probe and the controls are done; give the pages they touched back to the system.
        // This program is idle until a button is pressed, so this costs nothing and keeps the
        // resident footprint to its own few hundred kilobytes.
        EmptyWorkingSet(GetCurrentProcess());
        // ...and once more once the first paint has happened: drawing puts the control code back
        // in the working set, and the registry read pulls advapi32 in with it. It keeps coming
        // back after every repaint, so the timer stays and repeats.
        SetTimer(hwnd, 1, 2500, None);

        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    /// The rows of the GPU table, spelled as Windows reports them in the registry.
    #[test]
    fn gpu_tiers_follow_the_table() {
        let cases = [
            ("NVIDIA GeForce RTX 4090", Tier::Enough),
            ("NVIDIA GeForce RTX 4080 Laptop GPU", Tier::Enough),
            ("NVIDIA GeForce RTX 5080", Tier::Enough),
            ("NVIDIA GeForce RTX 4070", Tier::LooksEnough),
            ("NVIDIA GeForce RTX 4060 Laptop GPU", Tier::LooksEnough),
            ("NVIDIA GeForce RTX 5070 Ti", Tier::LooksEnough),
            ("NVIDIA GeForce RTX 3080", Tier::LooksEnough),
            ("NVIDIA GeForce RTX 3060", Tier::Barely),
            ("NVIDIA GeForce RTX 3060 Laptop GPU", Tier::Barely),
            ("NVIDIA GeForce RTX 2080", Tier::Barely),
            ("NVIDIA GeForce GTX 1660 SUPER", Tier::Cannot),
            ("NVIDIA GeForce MX150", Tier::Cannot),
            ("AMD Radeon RX 7900 XTX", Tier::Enough),
            ("AMD Radeon RX 7800 XT", Tier::Enough),
            ("AMD Radeon RX 7600M XT", Tier::Enough),
            ("AMD Radeon RX 6700 XT", Tier::LooksEnough),
            ("AMD Radeon RX 7600", Tier::LooksEnough),
            ("AMD Radeon RX 6600 XT", Tier::Barely),
            ("AMD Radeon RX 580", Tier::Cannot),
            ("AMD Radeon Vega 8 Graphics", Tier::Cannot),
            ("Intel(R) Arc(TM) A770 Graphics", Tier::Enough),
            ("Intel(R) Arc(TM) B580 Graphics", Tier::Enough),
            ("Intel(R) Arc(TM) A750 Graphics", Tier::LooksEnough),
            ("Intel(R) Arc(TM) A380 Graphics", Tier::Barely),
            ("Intel(R) UHD Graphics", Tier::Cannot),
        ];
        for (name, want) in cases {
            assert_eq!(classify_gpu(name), want, "{name}");
        }
    }

    #[test]
    fn cpu_tiers_follow_the_table() {
        let cases = [
            ("13th Gen Intel(R) Core(TM) i9-13950HX", Tier::Enough),
            ("Intel(R) Core(TM) i9-14900HX", Tier::Enough),
            ("Intel(R) Core(TM) Ultra 7 155H", Tier::Enough),
            ("Intel(R) Core(TM) Ultra 9 185H", Tier::Enough),
            ("Intel(R) Core(TM) i5-13600K", Tier::Enough),
            ("Intel(R) Core(TM) i7-13700K", Tier::Enough),
            ("Intel(R) Core(TM) i5-13400", Tier::LooksEnough),
            ("Intel(R) Core(TM) i5-12400", Tier::LooksEnough),
            ("12th Gen Intel(R) Core(TM) i7-12700H", Tier::LooksEnough),
            ("13th Gen Intel(R) Core(TM) i7-13700H", Tier::LooksEnough),
            ("Intel(R) Core(TM) i7-10750H", Tier::Barely),
            ("Intel(R) Core(TM) i5-10500H", Tier::Barely),
            ("Intel(R) Core(TM) i5-10400F CPU @ 2.90GHz", Tier::Barely),
            ("Intel(R) Core(TM) i5-10600K", Tier::Barely),
            ("Intel(R) Core(TM) i3-10110U", Tier::Cannot),
            ("Intel(R) Celeron(R) N5105 @ 2.00GHz", Tier::Cannot),
            ("AMD Ryzen 9 9950X3D 16-Core Processor", Tier::Enough),
            ("AMD Ryzen 7 7800X3D 8-Core Processor", Tier::Enough),
            ("AMD Ryzen 7 7840HS w/ Radeon 780M Graphics", Tier::Enough),
            ("AMD Ryzen 7 8845H w/ Radeon 780M Graphics", Tier::Enough),
            ("AMD Ryzen 5 5600X 6-Core Processor", Tier::LooksEnough),
            ("AMD Ryzen 7 5700X 8-Core Processor", Tier::LooksEnough),
            ("AMD Ryzen 5 6600H with Radeon Graphics", Tier::LooksEnough),
            ("AMD Ryzen 5 3600 6-Core Processor", Tier::Barely),
            ("AMD Ryzen 5 2600 Six-Core Processor", Tier::Barely),
            ("AMD Ryzen 5 4600H with Radeon Graphics", Tier::Barely),
            ("AMD Ryzen 3 1200 Quad-Core Processor", Tier::Cannot),
            ("AMD Athlon 3000G with Radeon Vega Graphics", Tier::Cannot),
        ];
        for (name, want) in cases {
            assert_eq!(classify_cpu(name), want, "{name}");
        }
    }

    #[test]
    fn the_laptop_preset_reproduces_the_measured_profile() {
        // 24 logical cores and 12 GB of VRAM is the machine the profile was measured on: the
        // preset must land exactly on the values that were validated there.
        let s = preset_settings(Preset::Laptop, Tier::Barely, 24, 12 * 1024 * 1024 * 1024);
        assert_eq!(s.threads, (12, 8, 6));
        assert_eq!(s.budgets, (1536, 1024));
        assert!(s.series_s);
    }

    #[test]
    fn other_machines_get_their_own_numbers() {
        let gb = 1024 * 1024 * 1024;
        // An 8-core, 4 GB card desktop: the same preset must not hand it laptop-sized numbers.
        let small = preset_settings(Preset::Saver, Tier::Cannot, 8, 4 * gb);
        assert_eq!(small.threads, (3, 2, 2));
        assert!(small.budgets.0 <= 1024 && small.budgets.1 <= 640);

        // A 32-core, 24 GB card desktop.
        let big = preset_settings(Preset::Desktop, Tier::Enough, 32, 24 * gb);
        assert_eq!(big.threads, (24, 15, 12));
        assert_eq!(big.budgets, (6144, 3072));
        assert!(!big.series_s);
        assert!(big.threads.0 > small.threads.0);
        assert!(big.budgets.0 > small.budgets.0);

        // Unknown VRAM must still produce a usable preset rather than zeros.
        let unknown = preset_settings(Preset::Laptop, Tier::Barely, 16, 0);
        assert!(unknown.budgets.0 >= 256 && unknown.budgets.1 >= 128);
    }

    #[test]
    fn auto_follows_the_memory_tier() {
        assert_eq!(Preset::Auto.resolve(Tier::Cannot), Preset::Saver);
        assert_eq!(Preset::Auto.resolve(Tier::Barely), Preset::Laptop);
        assert_eq!(Preset::Auto.resolve(Tier::LooksEnough), Preset::Mid);
        assert_eq!(Preset::Auto.resolve(Tier::Enough), Preset::Desktop);
        // An explicit choice is never overridden by the tables.
        assert_eq!(Preset::Desktop.resolve(Tier::Cannot), Preset::Desktop);
    }

    #[test]
    fn every_preset_manages_only_known_variables() {
        // Clearing MANAGED_ENV must cover everything the presets set, or switching presets
        // would leave the previous one's values behind.
        for (key, _) in BASE_ENV {
            assert!(MANAGED_ENV.contains(key), "{key} is set but never cleared");
        }
        for extra in [
            "VICTORY_THIN_THREADS",
            "VICTORY_UNDER_THREADS",
            "VICTORY_LAND_THREADS",
            "VICTORY_CARD_BUFFERS_MB",
            "VICTORY_CARD_WINDOWS_MB",
            "VICTORY_PIPELINE_WORKERS",
        ] {
            assert!(MANAGED_ENV.contains(&extra), "{extra} is set but never cleared");
        }
    }

    #[test]
    fn the_mouse_switch_is_stated_both_ways() {
        // Off must say so: leaving the variables out let a saved F1 value keep the keyboard and
        // mouse path on, and a real pad then answered nothing.
        let off = mouse_env(false, None);
        assert!(off.contains(&("VICTORY_MNK", Some("0".to_string()))), "{off:?}");
        assert!(off.contains(&("VICTORY_MOUSE_CAPTURE", Some("0".to_string()))), "{off:?}");
        assert!(off.contains(&("VICTORY_MNK_BINDINGS", None)), "{off:?}");
        // On keeps the stand-in pad the launcher has always used, with the native hook off.
        let on = mouse_env(true, Some(std::path::Path::new("C:\\v\\engine\\bindings.ini")));
        assert!(on.iter().any(|(k, v)| *k == "VICTORY_MNK_BINDINGS" && v.is_some()), "{on:?}");
        assert!(on.iter().any(|(k, v)| *k == "VICTORY_NATIVE_MOUSE" && v.as_deref() == Some("0")), "{on:?}");
        assert!(!on.iter().any(|(k, _)| *k == "VICTORY_MNK"), "{on:?}");
        // No bindings file: nothing to turn on, and nothing to break.
        assert!(mouse_env(true, None).is_empty());
    }
    #[test]
    fn the_menu_s_dlss_lines_decide_what_runs() {
        // What the F1 menu saved must decide the mode and whether frame generation runs; the
        // launcher's own switch only fills in when the menu saved nothing.
        assert_eq!(dlss_choice(Some("performance"), Some("0"), true), (false, "performance".to_string(), false, 2));
        assert_eq!(dlss_choice(Some("balanced"), Some("2"), false), (false, "balanced".to_string(), true, 2));
        assert_eq!(dlss_choice(Some("dlaa"), Some("4"), true), (false, "dlaa".to_string(), true, 4));
        assert_eq!(dlss_choice(Some("off"), Some("2"), true), (true, "quality".to_string(), true, 2));
        // Nothing saved: the launcher's checkbox decides, the mode stays quality.
        assert_eq!(dlss_choice(None, None, true), (false, "quality".to_string(), true, 2));
        assert_eq!(dlss_choice(None, None, false), (false, "quality".to_string(), false, 2));
        // A value the menu never writes is not taken as a mode.
        assert_eq!(dlss_choice(Some(""), None, false), (false, "quality".to_string(), false, 2));
        assert_eq!(dlss_choice(Some("nonsense"), None, false), (false, "nonsense".to_string(), false, 2));
    }
    #[test]
    fn the_menu_file_goes_over_the_launcher() {
        // What the F1 menu saved must reach the engine, and the paths must stay ours.
        let home = std::env::temp_dir().join("vicebox-menu-file-test");
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("victory-settings.txt"),
            "VICTORY_AMBIENT=0.5\r\nVICTORY_MENU_CONSOLE=series-x\r\nVICTORY_GAME_DIR=C:\\nope\r\nVICTORY_THIN=0\r\nVICTORY_MNK=1\r\nVICTORY_MOUSE_CAPTURE=1\r\n",
        )
        .unwrap();
        std::env::set_var("VICTORY_HOME", &home);
        let env = menu_env();
        assert!(env.iter().any(|(k, v)| k == "VICTORY_AMBIENT" && v == "0.5"), "{env:?}");
        assert!(env.iter().any(|(k, v)| k == "VICTORY_THIN" && v == "0"), "{env:?}");
        assert!(!env.iter().any(|(k, _)| k.starts_with("VICTORY_MENU_")), "{env:?}");
        assert!(!env.iter().any(|(k, _)| k == "VICTORY_GAME_DIR"), "{env:?}");
        // The mouse switch belongs to the launcher: a saved value must not turn it back on.
        assert!(!env.iter().any(|(k, _)| k == "VICTORY_MNK"), "{env:?}");
        assert!(!env.iter().any(|(k, _)| k == "VICTORY_MOUSE_CAPTURE"), "{env:?}");
        assert_eq!(menu_setting("VICTORY_MENU_CONSOLE").as_deref(), Some("series-x"));
        std::env::remove_var("VICTORY_HOME");
        let _ = std::fs::remove_dir_all(&home);
    }
    #[test]
    fn the_automatic_tier_leaves_the_card_to_the_engine() {
        // November 2026: the engine sizes the card's memory from the card it finds, and measured
        // that profile at 27.5 fps against 16.4 for the blanket numbers. Anything the launcher sets
        // would override it, so the automatic tier must set none of it.
        let auto = preset_env(Preset::Auto, Tier::Barely, 24, 12 * 1024 * 1024 * 1024);
        for key in CARD_BUDGET_ENV {
            assert!(
                !auto.iter().any(|(k, _)| k == key),
                "{key} must be left to the engine on the automatic tier"
            );
        }
        // A tier the user picked on purpose still says what it wants.
        let laptop = preset_env(Preset::Laptop, Tier::Barely, 24, 12 * 1024 * 1024 * 1024);
        for key in CARD_BUDGET_ENV {
            assert!(
                laptop.iter().any(|(k, _)| k == key),
                "{key} must be set on an explicit tier"
            );
        }
    }

    #[test]
    fn few_cores_get_three_pipeline_workers() {
        let get = |cores: usize| -> Option<String> {
            preset_env(Preset::Laptop, Tier::Barely, cores, 12 * 1024 * 1024 * 1024)
                .into_iter()
                .find(|(k, _)| k == "VICTORY_PIPELINE_WORKERS")
                .map(|(_, v)| v)
        };
        // Upstream's own rule: ten workers beside the page-mapping threads left pipelines unmade
        // at the start of the world on eight cores.
        assert_eq!(get(4).as_deref(), Some("3"));
        assert_eq!(get(8).as_deref(), Some("3"));
        assert_eq!(get(12), None);
        assert_eq!(get(24), None);
    }

    #[test]
    fn preset_env_is_stable_and_complete() {
        let env = preset_env(Preset::Laptop, Tier::Barely, 24, 12 * 1024 * 1024 * 1024);
        let get = |name: &str| -> Option<String> {
            env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
        };
        assert_eq!(get("VICTORY_THIN_THREADS").as_deref(), Some("12"));
        assert_eq!(get("VICTORY_UNDER_THREADS").as_deref(), Some("8"));
        assert_eq!(get("VICTORY_LAND_THREADS").as_deref(), Some("6"));
        assert_eq!(get("VICTORY_CARD_BUFFERS_MB").as_deref(), Some("1536"));
        assert_eq!(get("VICTORY_CARD_WINDOWS_MB").as_deref(), Some("1024"));
        // No duplicates: a repeated key would make the result depend on iteration order.
        let mut names: Vec<&String> = env.iter().map(|(k, _)| k).collect();
        let before = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), before);
    }

    #[test]
    fn device_desc_is_cleaned_but_never_second_guessed() {
        // INF-referenced values carry "@inf,%token%;" in front of the name.
        assert_eq!(
            clean_device_desc("@oem12.inf,%nvidia_dev.27a0%;NVIDIA GeForce RTX 4080 Laptop GPU"),
            "NVIDIA GeForce RTX 4080 Laptop GPU"
        );
        assert_eq!(
            clean_device_desc("  @basicdisplay.inf,%msbddfallbackname%;Microsoft Basic Display Driver  "),
            "Microsoft Basic Display Driver"
        );
        // A value typed by hand has no prefix and comes back untouched.
        assert_eq!(
            clean_device_desc("NVIDIA GeForce RTX 4090 Laptop GPU"),
            "NVIDIA GeForce RTX 4090 Laptop GPU"
        );
        assert_eq!(clean_device_desc("RTX 5090"), "RTX 5090");
    }

    #[test]
    fn the_rating_follows_whatever_name_the_user_sets() {
        // DeviceDesc is editable on purpose: whatever it says is what this launcher believes.
        // Names without the vendor word must still be understood.
        for (name, want) in [
            ("NVIDIA GeForce RTX 5090", Tier::Enough),
            ("RTX 5090", Tier::Enough),
            ("RTX 4090", Tier::Enough),
            ("RTX 4060", Tier::LooksEnough),
            ("RTX 3060", Tier::Barely),
            ("GTX 1650", Tier::Cannot),
            ("RX 7900 XTX", Tier::Enough),
            ("RX 6600", Tier::Barely),
            ("Arc A770", Tier::Enough),
            // Something the tables do not know is shown as unknown, not guessed at.
            ("My Fancy GPU", Tier::Unknown),
        ] {
            assert_eq!(classify_gpu(name), want, "{name}");
        }
    }

    #[test]
    fn memory_tiers_follow_the_table() {
        let gib = 1024.0 * 1024.0 * 1024.0;
        assert_eq!(classify_ram((8.0 * gib) as u64), Tier::Cannot);
        assert_eq!(classify_ram((15.7 * gib) as u64), Tier::Barely);
        assert_eq!(classify_ram((16.0 * gib) as u64), Tier::Barely);
        assert_eq!(classify_ram((32.0 * gib) as u64), Tier::LooksEnough);
        assert_eq!(classify_ram((47.0 * gib) as u64), Tier::Enough);
        assert_eq!(classify_ram((64.0 * gib) as u64), Tier::Enough);
    }

    #[test]
    fn the_three_colours_are_ordered_green_to_red() {
        let red = Tier::Cannot.color();
        let orange = Tier::Barely.color();
        let amber = Tier::LooksEnough.color();
        let green = Tier::Enough.color();
        assert_eq!(red & 0xFF, 0xC8);     // red channel high
        assert_eq!(green >> 8 & 0xFF, 0x7A); // green channel high
        assert_ne!(red, orange);
        assert_ne!(orange, amber);
        assert_ne!(amber, green);
    }
}
//! Runtime system-font resolution (qimu fork patch — branch `qimu/no-embedded-fonts`).
//!
//! This crate used to weld three faces into every binary that links it: Inter
//! Regular and Inter SemiBold (through [`crate::document_latin_fonts`]) and
//! Dancing Script plus a second copy of Inter Regular (through
//! [`crate::script`]) — about 1.38 MB of font bytes a consumer pays for even
//! when it never writes text (qimu only rasterises PDF previews through
//! pdfcraft-render). Those `include_bytes!` are gone in this fork. The faces
//! are resolved from the fonts already installed on the machine, the same
//! approach as `pdfcraft-render`'s `system_font` module and the directory
//! scan in deckcraft-fonts: read at runtime, never embedded, shipped,
//! committed or copied.
//!
//! Resolution is best-effort by design (AGENTS.md §1.4's rule for the
//! viewer's system faces, applied here to the document/script faces):
//! a machine with no matching installed face yields `None`/empty and every
//! caller keeps working — writing falls back to the standard-14 metrics and
//! the remaining faces, exactly as it already does when `CRAFT_FONTS` is
//! empty. Nothing here panics: every filesystem and parse failure is a skip.
//!
//! Only standalone `.ttf`/`.otf` files are catalogued. Font collections
//! (`.ttc`) are skipped: the consumers of these faces treat the bytes as one
//! face, and every family in the chains below ships as standalone files on
//! Windows, macOS and Linux.

use std::path::PathBuf;
use std::sync::OnceLock;

use skrifa::MetadataProvider as _;
use skrifa::string::StringId;

/// A file larger than this is not a single text face; don't read it.
const MAX_FILE_BYTES: u64 = 32 << 20;
/// Stop cataloguing after this many files so a pathological font directory
/// can't turn the first lookup into a long stall.
const MAX_FILES: usize = 8192;
/// Font directories nest per-family on Linux; three levels is plenty.
const MAX_DEPTH: u32 = 3;

/// The Latin document/UI chain, in preference order. Mirrors the chain
/// deckcraft-fonts uses for its UI faces, extended with Inter first (the
/// face this crate used to embed) and Segoe UI last (always present on
/// Windows, where Inter/Arial usually win earlier anyway).
pub(crate) const LATIN_FAMILIES: &[&str] = &["Inter", "Helvetica Neue", "Arial", "Liberation Sans", "DejaVu Sans", "Segoe UI"];

/// Script faces for typed signatures, in preference order: the face this
/// crate used to embed, then the script faces that ship with Windows and
/// macOS. When none is installed the caller falls back to the Latin face,
/// so a signature still draws — in a plainer hand.
pub(crate) const SCRIPT_FAMILIES: &[&str] = &["Dancing Script", "Segoe Script", "Brush Script MT", "Segoe Print", "Comic Sans MS"];

/// Which weight of a family a caller wants.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Want {
    Regular,
    SemiBold,
    Bold,
}

/// A resolved system face. The strings and bytes are leaked once per
/// resolution (a handful of faces per process) so the face can carry the
/// `&'static` shape the crate's font API has always had.
pub(crate) struct SystemFace {
    /// The family name as the font itself reports it (e.g. `"Arial"`).
    pub family: &'static str,
    /// The subfamily as the font reports it (e.g. `"Regular"`, `"Bold"`).
    pub style: &'static str,
    /// The whole font file's bytes.
    pub bytes: &'static [u8],
}

/// One catalogued face: where it lives and what it calls itself.
struct FaceEntry {
    families: Vec<String>,
    style: String,
    style_lower: String,
    italic: bool,
    path: PathBuf,
}

/// The process-wide catalogue of installed standalone faces, built once.
fn catalog() -> &'static [FaceEntry] {
    static CATALOG: OnceLock<Vec<FaceEntry>> = OnceLock::new();
    CATALOG.get_or_init(build_catalog).as_slice()
}

fn build_catalog() -> Vec<FaceEntry> {
    let mut entries = Vec::new();
    for dir in font_dirs() {
        scan_dir(&dir, 0, &mut entries);
        if entries.len() >= MAX_FILES {
            break;
        }
    }
    entries
}

fn scan_dir(dir: &std::path::Path, depth: u32, entries: &mut Vec<FaceEntry>) {
    let Ok(read) = std::fs::read_dir(dir) else { return };
    for entry in read.flatten() {
        if entries.len() >= MAX_FILES {
            return;
        }
        let path = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            if depth < MAX_DEPTH {
                scan_dir(&path, depth + 1, entries);
            }
        } else if kind.is_file() && is_font_file(&path) {
            if let Some(face) = probe_file(&path) {
                entries.push(face);
            }
        }
    }
}

fn is_font_file(path: &std::path::Path) -> bool {
    path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case("ttf") || ext.eq_ignore_ascii_case("otf"))
}

/// Read just the head of a candidate file and record its names. The head
/// covers the name table of any ordinary face; a face whose names sit
/// deeper is skipped rather than read whole (the full read happens once,
/// for the chosen face only).
fn probe_file(path: &std::path::Path) -> Option<FaceEntry> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path).ok()?;
    let mut head = Vec::new();
    file.by_ref().take(256 << 10).read_to_end(&mut head).ok()?;
    let font = skrifa::FontRef::new(&head).ok()?;
    let names = |id: StringId| font.localized_strings(id).map(|s| s.chars().collect::<String>()).collect::<Vec<_>>();
    let mut families = names(StringId::FAMILY_NAME);
    families.extend(names(StringId::TYPOGRAPHIC_FAMILY_NAME));
    families.retain(|name| !name.trim().is_empty());
    if families.is_empty() {
        return None;
    }
    let style = names(StringId::SUBFAMILY_NAME).into_iter().next().unwrap_or_else(|| "Regular".to_owned());
    let style_lower = style.to_ascii_lowercase();
    let italic = style_lower.contains("italic") || style_lower.contains("oblique");
    Some(FaceEntry { families, style, style_lower, italic, path: path.to_path_buf() })
}

/// The directories fonts are installed in, per platform. Missing
/// directories are fine — the scan skips what it can't read.
fn font_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if cfg!(windows) {
        let root =
            std::env::var_os("WINDIR").or_else(|| std::env::var_os("SystemRoot")).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        dirs.push(root.join("Fonts"));
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            dirs.push(PathBuf::from(local).join("Microsoft").join("Windows").join("Fonts"));
        }
    } else if cfg!(target_os = "macos") {
        dirs.push(PathBuf::from("/System/Library/Fonts"));
        dirs.push(PathBuf::from("/System/Library/Fonts/Supplemental"));
        dirs.push(PathBuf::from("/Library/Fonts"));
        if let Some(home) = std::env::var_os("HOME") {
            dirs.push(PathBuf::from(home).join("Library").join("Fonts"));
        }
    } else {
        dirs.push(PathBuf::from("/usr/share/fonts"));
        dirs.push(PathBuf::from("/usr/local/share/fonts"));
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            dirs.push(home.join(".fonts"));
            dirs.push(home.join(".local").join("share").join("fonts"));
        }
    }
    dirs
}

/// How well a face's subfamily matches the wanted weight. Lower is better;
/// `None` scores are not distinguished — every face of the right family is
/// a candidate, the score only orders them.
fn style_score(style_lower: &str, italic: bool, want: Want) -> u32 {
    let semibold = style_lower.contains("semibold") || style_lower.contains("demi");
    let bold = !semibold && style_lower.contains("bold");
    let black = style_lower.contains("black") || style_lower.contains("heavy");
    let medium = style_lower.contains("medium");
    let light = style_lower.contains("light") || style_lower.contains("thin");
    let regular = !semibold && !bold && !black && !medium && !light;
    let base = match want {
        Want::Regular => {
            if regular {
                0
            } else if medium {
                3
            } else if light {
                4
            } else if semibold {
                5
            } else if bold {
                6
            } else {
                7
            }
        }
        Want::SemiBold => {
            if semibold {
                0
            } else if bold {
                1
            } else if medium {
                2
            } else if regular {
                3
            } else if black {
                4
            } else {
                5
            }
        }
        Want::Bold => {
            if bold {
                0
            } else if semibold {
                1
            } else if black {
                2
            } else if medium {
                3
            } else if regular {
                4
            } else {
                5
            }
        }
    };
    // An italic face is never what these callers want; keep it as the last
    // resort rather than excluding it outright.
    base + if italic { 10 } else { 0 }
}

/// Resolve the best installed face for the first family in `families` that
/// has one. Two passes: a close style match anywhere in the chain beats an
/// exact family with the wrong weight (Inter Regular alone does not satisfy
/// a bold request while Arial Bold is installed); failing that, the first
/// family with any face wins, best style first.
pub(crate) fn system_face(families: &[&str], want: Want) -> Option<SystemFace> {
    let entries = catalog();
    let matches = |entry: &FaceEntry, family: &str| entry.families.iter().any(|name| name.eq_ignore_ascii_case(family));
    let pick = |close_only: bool| -> Option<&FaceEntry> {
        for family in families {
            let mut best: Option<(&FaceEntry, u32)> = None;
            for entry in entries.iter().filter(|entry| matches(entry, family)) {
                let score = style_score(&entry.style_lower, entry.italic, want);
                if close_only && score > 1 {
                    continue;
                }
                if best.is_none_or(|(_, best_score)| score < best_score) {
                    best = Some((entry, score));
                }
            }
            if let Some((entry, _)) = best {
                return Some(entry);
            }
        }
        None
    };
    let entry = pick(true).or_else(|| pick(false))?;
    let bytes = read_face_bytes(&entry.path)?;
    let family: &'static str = Box::leak(entry.families.first()?.clone().into_boxed_str());
    let style: &'static str = Box::leak(entry.style.clone().into_boxed_str());
    Some(SystemFace { family, style, bytes })
}

fn read_face_bytes(path: &std::path::Path) -> Option<&'static [u8]> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    // The chosen file must still parse as a font (it was probed from its
    // head; a full parse here is the cheap final word).
    skrifa::FontRef::new(&bytes).ok()?;
    Some(Box::leak(bytes.into_boxed_slice()))
}

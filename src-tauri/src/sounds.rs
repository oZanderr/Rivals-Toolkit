//! Sound mod builder backed by rebnk for BNK parsing/repacking.

use std::collections::HashMap;
use std::fs;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use rayon::prelude::*;

use crate::audio;
use crate::concurrency;
use crate::pak;
use crate::pak::crypto::open_pak;

const ILLEGAL_NAME_CHARS: &[char] = &['/', '\\', ':', '*', '?', '"', '<', '>', '|'];

/// Reject mod names that could escape the chosen output directory or contain
/// characters disallowed on Windows file systems.
fn sanitize_mod_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Mod name cannot be empty".into());
    }
    if trimmed == "." || trimmed == ".." || trimmed.contains("..") {
        return Err("Mod name cannot contain '..'".into());
    }
    if trimmed.contains(ILLEGAL_NAME_CHARS) {
        return Err("Mod name contains illegal characters".into());
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err("Mod name contains control characters".into());
    }
    Ok(trimmed.to_string())
}

static BNK_CACHE: OnceLock<Mutex<HashMap<String, Vec<u8>>>> = OnceLock::new();

const BNK_ENTRY_NAME: &str = "Marvel/Content/WwiseAudio/bnk_ui_battle.bnk";
const BNK_MATCH: &str = "bnk_ui_battle.bnk";

/// A slot names its HIRC Sound object, not the media it plays: game updates re-source sounds
/// under new media ids while the objects keep theirs.
struct SoundSlot {
    sound_id: u32,
    key: &'static str,
    label: &'static str,
}

/// Sounds silenced when their trigger slot is replaced (e.g. avoid overlap of duplicate SFX).
const SILENCE_COMPANIONS: &[(u32, &str)] = &[(480701051, "bodyshot_kill")];

const SOUND_SLOTS: &[SoundSlot] = &[
    SoundSlot {
        sound_id: 181235746,
        key: "bodyshot_hit",
        label: "bodyshot hit",
    },
    SoundSlot {
        sound_id: 708656394,
        key: "headshot_hit",
        label: "headshot hit",
    },
    SoundSlot {
        sound_id: 731184180,
        key: "bodyshot_kill",
        label: "bodyshot kill",
    },
    SoundSlot {
        sound_id: 192899273,
        key: "headshot_kill",
        label: "headshot kill",
    },
    SoundSlot {
        sound_id: 334283044,
        key: "killstreak_2k",
        label: "double kill",
    },
    SoundSlot {
        sound_id: 525712677,
        key: "killstreak_3k",
        label: "triple kill",
    },
    SoundSlot {
        sound_id: 637540727,
        key: "killstreak_4k",
        label: "quad kill",
    },
    SoundSlot {
        sound_id: 45999626,
        key: "killstreak_5k",
        label: "penta kill",
    },
    SoundSlot {
        sound_id: 832398519,
        key: "killstreak_6k",
        label: "hexa kill",
    },
    SoundSlot {
        sound_id: 555359969,
        key: "killstreak_7k",
        label: "septa kill",
    },
    SoundSlot {
        sound_id: 1061051116,
        key: "heal_direct",
        label: "heal tick",
    },
    SoundSlot {
        sound_id: 252214716,
        key: "heal_pack_pickup",
        label: "health pack",
    },
    SoundSlot {
        sound_id: 930787928,
        key: "kf_assist",
        label: "kill assist",
    },
    SoundSlot {
        sound_id: 839726276,
        key: "kf_heal_to_kill",
        label: "healed teammate killed enemy",
    },
    SoundSlot {
        sound_id: 832200547,
        key: "kf_teammate_kill",
        label: "teammate kill",
    },
    SoundSlot {
        sound_id: 497199162,
        key: "kf_teammate_died",
        label: "teammate killed",
    },
];

/// The media id each HIRC Sound object of a bank plays, by object id.
fn sound_sources(bnk: &rebnk::BnkFile) -> HashMap<u32, u32> {
    let mut sources = HashMap::new();
    let Some(hirc) = bnk.sections.iter().find_map(|section| match section {
        rebnk::Section::Raw(raw) if &raw.tag == b"HIRC" => Some(raw.body.as_slice()),
        _ => None,
    }) else {
        return sources;
    };
    let read_u32 = |at: usize| {
        hirc.get(at..at + 4)
            .and_then(|b| b.try_into().ok())
            .map(u32::from_le_bytes)
    };
    let mut pos = 4;
    while let Some(&kind) = hirc.get(pos)
        && let Some(size) = read_u32(pos + 1)
    {
        // A Sound's body: its id, plugin id, stream type, then its media id.
        if kind == 2
            && let Some(id) = read_u32(pos + 5)
            && let Some(media) = read_u32(pos + 14)
        {
            sources.insert(id, media);
        }
        pos += 5 + size as usize;
    }
    sources
}

fn sound_media<'a>(
    bnk: &'a rebnk::BnkFile,
    sources: &HashMap<u32, u32>,
    sound_id: u32,
) -> Option<&'a rebnk::WemEntry> {
    let media = sources.get(&sound_id)?;
    bnk.wems.iter().find(|w| w.id == *media)
}

const SILENCE_SAMPLE_RATE: u32 = 48000;
/// 10ms of silence at 48kHz.
const SILENCE_FRAMES: u32 = SILENCE_SAMPLE_RATE / 100;
/// Stereo 16-bit: 2 channels * 2 bytes per sample.
const STEREO_BYTES_PER_FRAME: u32 = 4;
const SILENCE_PCM_BYTES: u32 = SILENCE_FRAMES * STEREO_BYTES_PER_FRAME;

fn silence_wem() -> Vec<u8> {
    let mut wem = audio::build_wem_header(SILENCE_PCM_BYTES, SILENCE_SAMPLE_RATE);
    wem.resize(wem.len() + SILENCE_PCM_BYTES as usize, 0);
    wem
}

fn find_bnk_entry(files: &[String]) -> Option<String> {
    files
        .iter()
        .find(|f| f.eq_ignore_ascii_case(BNK_ENTRY_NAME))
        .or_else(|| {
            files
                .iter()
                .find(|f| f.to_ascii_lowercase().ends_with(BNK_MATCH))
        })
        .cloned()
}

fn find_source_bnk(game_root: &str) -> Result<(PathBuf, String), String> {
    let paks_dir = crate::paths::paks_dir(game_root);
    if !paks_dir.is_dir() {
        return Err(format!("Paks directory not found: {}", paks_dir.display()));
    }

    let mut pak_candidates: Vec<PathBuf> = walkdir::WalkDir::new(&paks_dir)
        .max_depth(1)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("pak"))
        .filter(|e| {
            let Ok(rel) = e.path().strip_prefix(&paks_dir) else {
                return false;
            };
            !rel.parent()
                .and_then(|p| p.iter().next())
                .is_some_and(|segment| segment.to_string_lossy().starts_with('~'))
        })
        .map(|e| e.path().to_path_buf())
        .collect();

    pak_candidates.sort_by(|a, b| {
        let a_is_patch = a
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.to_ascii_lowercase().starts_with("patch_"));
        let b_is_patch = b
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.to_ascii_lowercase().starts_with("patch_"));
        a_is_patch.cmp(&b_is_patch).then_with(|| a.cmp(b))
    });

    // Sort puts patch paks last; last hit wins so patch overrides base content.
    let mut found: Option<(PathBuf, String)> = None;
    for pak_path in &pak_candidates {
        let pak = match open_pak(pak_path) {
            Ok(p) => p,
            Err(_) => continue,
        };
        if let Some(entry) = find_bnk_entry(&pak.files()) {
            found = Some((pak_path.clone(), entry));
        }
    }

    found.ok_or_else(|| {
        format!(
            "{BNK_MATCH} not found in any game pak under {}",
            paks_dir.display()
        )
    })
}

fn read_bnk_from_pak(pak_path: &Path, entry: &str) -> Result<Vec<u8>, String> {
    let pak = open_pak(pak_path)?;
    let mut reader = BufReader::new(fs::File::open(pak_path).map_err(|e| e.to_string())?);
    let mut out = Vec::new();
    pak.read_file(entry, &mut reader, &mut out)
        .map_err(|e| format!("Failed to extract BNK from {}: {e}", pak_path.display()))?;
    Ok(out)
}

fn get_or_extract_bnk(game_root: &str) -> Result<Vec<u8>, String> {
    let cache = BNK_CACHE.get_or_init(|| Mutex::new(HashMap::new()));

    if let Some(bytes) = cache
        .lock()
        .map_err(|e| format!("BNK cache lock poisoned: {e}"))?
        .get(game_root)
        .cloned()
    {
        return Ok(bytes);
    }

    let (source_pak, entry) = find_source_bnk(game_root)?;
    let bytes = read_bnk_from_pak(&source_pak, &entry)?;

    cache
        .lock()
        .map_err(|e| format!("BNK cache lock poisoned: {e}"))?
        .insert(game_root.to_string(), bytes.clone());

    Ok(bytes)
}

/// Per-slot sound input: source audio path and optional gain in decibels.
#[derive(serde::Deserialize)]
pub(crate) struct SoundInput {
    path: String,
    #[serde(default)]
    gain_db: f32,
}

fn build_sound_pak(
    game_root: &str,
    wavs: &HashMap<String, SoundInput>,
    output_pak: &str,
) -> Result<String, String> {
    if wavs.is_empty() {
        return Err("At least one sound must be provided".into());
    }

    let bnk_bytes = get_or_extract_bnk(game_root)?;

    if bnk_bytes.len() < 8 || &bnk_bytes[0..4] != b"BKHD" {
        return Err("Extracted BNK appears corrupt or has unexpected header".to_string());
    }

    let bnk = rebnk::parse_bnk_from_bytes(&bnk_bytes, Path::new(BNK_ENTRY_NAME))
        .map_err(|e| format!("Failed to parse BNK: {e}"))?;

    let sources = sound_sources(&bnk);

    // Verify all requested slots exist in BNK before doing expensive WAV conversion.
    let mut pending: Vec<(u32, &'static str, &SoundInput)> = Vec::new();
    for slot in SOUND_SLOTS {
        let Some(input) = wavs.get(slot.key) else {
            continue;
        };
        let Some(wem) = sound_media(&bnk, &sources, slot.sound_id) else {
            return Err(format!(
                "Sound {} ({}) not found in {BNK_MATCH}; the game may have been updated",
                slot.sound_id, slot.label
            ));
        };
        pending.push((wem.id, slot.label, input));
    }

    let converted: Vec<(u32, &'static str, Vec<u8>)> = concurrency::POOL.install(|| {
        pending
            .par_iter()
            .map(|&(wem_id, label, input)| {
                let (wem_bytes, _) =
                    audio::convert_to_bytes_with_gain(Path::new(&input.path), input.gain_db)
                        .map_err(|e| format!("{label} WAV conversion failed: {e}"))?;
                Ok((wem_id, label, wem_bytes))
            })
            .collect::<Result<Vec<_>, String>>()
    })?;

    let mut replacements: HashMap<u32, Vec<u8>> = HashMap::new();
    let mut summary_parts: Vec<String> = Vec::new();
    for (wem_id, label, bytes) in converted {
        replacements.insert(wem_id, bytes);
        summary_parts.push(label.to_string());
    }

    for &(companion, trigger_key) in SILENCE_COMPANIONS {
        if wavs.contains_key(trigger_key)
            && let Some(wem) = sound_media(&bnk, &sources, companion)
            && !replacements.contains_key(&wem.id)
        {
            replacements.insert(wem.id, silence_wem());
        }
    }

    let patched_bnk = rebnk::pack_to_bytes(&bnk, &replacements)
        .map_err(|e| format!("Failed to repack BNK: {e}"))?;

    pak::write_pak_bytes(output_pak, vec![(BNK_ENTRY_NAME.to_string(), patched_bnk)])?;

    let summary = summary_parts.join(" + ");
    Ok(format!("Sound mod created with {summary} sound(s)"))
}

struct ExtractedSoundMod {
    out_dir: PathBuf,
    slot_paths: HashMap<String, PathBuf>,
    extracted_labels: Vec<String>,
    baseline_warning: Option<String>,
}

fn derive_mod_name_from_pak(pak_path: &Path) -> String {
    let stem = pak_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("sound_mod");
    stem.strip_suffix("_P")
        .and_then(|s| s.rsplit_once('_').map(|(base, _)| base))
        .unwrap_or(stem)
        .to_string()
}

fn extract_sound_pak_core(
    game_root: &str,
    pak_path: &Path,
    output_dir: &Path,
) -> Result<ExtractedSoundMod, String> {
    let pak = open_pak(pak_path)?;

    let entry = find_bnk_entry(&pak.files()).ok_or_else(|| {
        format!(
            "{BNK_MATCH} not found in {}; this may not be a sound mod",
            pak_path.display()
        )
    })?;

    let bnk_bytes = read_bnk_from_pak(pak_path, &entry)?;
    let bnk = rebnk::parse_bnk_from_bytes(&bnk_bytes, Path::new(BNK_ENTRY_NAME))
        .map_err(|e| format!("Failed to parse BNK: {e}"))?;
    let sources = sound_sources(&bnk);

    // Load original game BNK for comparison. If unavailable, every slot present
    // in the mod's BNK is extracted (no diff filter); the caller is told so.
    let (original_bnk, baseline_warning) = match get_or_extract_bnk(game_root) {
        Ok(bytes) => match rebnk::parse_bnk_from_bytes(&bytes, Path::new(BNK_ENTRY_NAME)) {
            Ok(parsed) => {
                let sources = sound_sources(&parsed);
                (Some((parsed, sources)), None)
            }
            Err(e) => {
                eprintln!("rivals-toolkit: failed to parse game BNK for baseline diff: {e}");
                (None, Some(format!("could not parse game BNK ({e})")))
            }
        },
        Err(e) => {
            eprintln!("rivals-toolkit: failed to load game BNK for baseline diff: {e}");
            (None, Some(format!("could not load game BNK ({e})")))
        }
    };

    let folder_name = derive_mod_name_from_pak(pak_path);
    let out_dir = output_dir.join(&folder_name);
    fs::create_dir_all(&out_dir).map_err(|e| format!("Failed to create output directory: {e}"))?;

    let mut extracted: Vec<String> = Vec::new();
    let mut slot_paths: HashMap<String, PathBuf> = HashMap::new();

    for slot in SOUND_SLOTS {
        let Some(wem) = sound_media(&bnk, &sources, slot.sound_id) else {
            continue;
        };

        // Skip WEMs that match the original game data
        if let Some((orig, orig_sources)) = &original_bnk
            && let Some(orig_wem) = sound_media(orig, orig_sources, slot.sound_id)
            && wem.data == orig_wem.data
        {
            continue;
        }

        let wav_bytes = crate::audio::wem_to_wav(&wem.data)
            .map_err(|e| format!("Failed to convert {} WEM to WAV: {e}", slot.label))?;
        let out_path = out_dir.join(format!("{}.wav", slot.key));
        fs::write(&out_path, wav_bytes)
            .map_err(|e| format!("Failed to write {}: {e}", out_path.display()))?;
        extracted.push(slot.label.to_string());
        slot_paths.insert(slot.key.to_string(), out_path);
    }

    Ok(ExtractedSoundMod {
        out_dir,
        slot_paths,
        extracted_labels: extracted,
        baseline_warning,
    })
}

fn extract_sound_pak(game_root: &str, pak_path: &str, output_dir: &str) -> Result<String, String> {
    let result = extract_sound_pak_core(game_root, Path::new(pak_path), Path::new(output_dir))?;
    if result.extracted_labels.is_empty() {
        return Err(match result.baseline_warning {
            Some(w) => format!("No sounds extracted ({w})"),
            None => "No modified sounds found in this mod".to_string(),
        });
    }
    let summary = result.extracted_labels.join(" + ");
    let mut msg = format!(
        "Extracted {summary} sound(s) to {}",
        result.out_dir.display()
    );
    if let Some(w) = result.baseline_warning {
        msg.push_str(&format!(" (note: {w}; all slot sounds extracted)"));
    }
    Ok(msg)
}

fn hitsound_edit_cache_dir() -> Result<PathBuf, String> {
    dirs::cache_dir()
        .map(|d| d.join("rivals-toolkit").join("hitsound-edit"))
        .ok_or_else(|| "Cache directory unavailable".to_string())
}

#[derive(serde::Serialize)]
pub(crate) struct LoadedSoundMod {
    mod_name: String,
    slots: HashMap<String, String>,
    missing_baseline: Option<String>,
}

fn load_sound_mod_for_edit_impl(game_root: &str, pak_path: &str) -> Result<LoadedSoundMod, String> {
    let cache_root = hitsound_edit_cache_dir()?;
    if cache_root.exists() {
        fs::remove_dir_all(&cache_root).map_err(|e| format!("clear hitsound-edit cache: {e}"))?;
    }
    fs::create_dir_all(&cache_root).map_err(|e| format!("create hitsound-edit cache: {e}"))?;

    let extracted = extract_sound_pak_core(game_root, Path::new(pak_path), &cache_root)?;
    if extracted.slot_paths.is_empty() {
        return Err(match extracted.baseline_warning {
            Some(w) => format!("No modified sounds found in this mod ({w})"),
            None => "No modified sounds found in this mod".to_string(),
        });
    }

    let mod_name = derive_mod_name_from_pak(Path::new(pak_path));
    let slots: HashMap<String, String> = extracted
        .slot_paths
        .into_iter()
        .map(|(k, p)| (k, p.to_string_lossy().into_owned()))
        .collect();

    Ok(LoadedSoundMod {
        mod_name,
        slots,
        missing_baseline: extracted.baseline_warning,
    })
}

#[tauri::command]
pub(crate) async fn build_sound_mod(
    game_root: String,
    wavs: HashMap<String, SoundInput>,
    mod_name: String,
    output_dir: String,
) -> Result<String, String> {
    let safe_mod_name = sanitize_mod_name(&mod_name)?;
    tauri::async_runtime::spawn_blocking(move || {
        let output_path = Path::new(&output_dir).join(format!("{safe_mod_name}_9999999_P.pak"));
        let result = build_sound_pak(&game_root, &wavs, &output_path.to_string_lossy())?;
        Ok::<_, String>(format!("{result} -> {}", output_path.display()))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn extract_sound_wavs(
    game_root: String,
    pak_path: String,
    output_dir: String,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        extract_sound_pak(&game_root, &pak_path, &output_dir)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub(crate) async fn load_sound_mod_for_edit(
    game_root: String,
    pak_path: String,
) -> Result<LoadedSoundMod, String> {
    tauri::async_runtime::spawn_blocking(move || {
        load_sound_mod_for_edit_impl(&game_root, &pak_path)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path;

    use super::{
        BNK_ENTRY_NAME, SILENCE_COMPANIONS, SOUND_SLOTS, get_or_extract_bnk, sanitize_mod_name,
        sound_media, sound_sources,
    };

    fn hirc_object(kind: u8, id: u32, rest: &[u8]) -> Vec<u8> {
        let mut object = vec![kind];
        object.extend((4 + rest.len() as u32).to_le_bytes());
        object.extend(id.to_le_bytes());
        object.extend(rest);
        object
    }

    fn sound(id: u32, media: u32) -> Vec<u8> {
        let mut rest = 0x0004_0001u32.to_le_bytes().to_vec();
        rest.push(0);
        rest.extend(media.to_le_bytes());
        rest.extend(100u32.to_le_bytes());
        hirc_object(2, id, &rest)
    }

    #[test]
    fn sound_objects_name_the_media_they_play() {
        let mut body = 3u32.to_le_bytes().to_vec();
        body.extend(sound(731184180, 1066162906));
        body.extend(hirc_object(4, 5, &[1, 2, 3]));
        body.extend(sound(480701051, 1071347263));
        body.extend([2, 200, 0]);
        let bnk = rebnk::BnkFile {
            name: String::new(),
            wems: Vec::new(),
            sections: vec![rebnk::Section::Raw(rebnk::RawSection {
                tag: *b"HIRC",
                body,
            })],
        };
        assert_eq!(
            sound_sources(&bnk),
            HashMap::from([(731184180, 1066162906), (480701051, 1071347263)])
        );
    }

    /// Set `RIVALS_GAME_ROOT` (and `OODLE_LIB_PATH`) to a real install to run this.
    #[test]
    fn every_slot_plays_media_in_the_games_bank() {
        let Ok(game_root) = std::env::var("RIVALS_GAME_ROOT") else {
            return;
        };
        let bytes = get_or_extract_bnk(&game_root).unwrap();
        let bnk = rebnk::parse_bnk_from_bytes(&bytes, Path::new(BNK_ENTRY_NAME)).unwrap();
        let sources = sound_sources(&bnk);
        let missing: Vec<u32> = SOUND_SLOTS
            .iter()
            .map(|slot| slot.sound_id)
            .chain(SILENCE_COMPANIONS.iter().map(|&(id, _)| id))
            .filter(|&id| sound_media(&bnk, &sources, id).is_none())
            .collect();
        assert!(missing.is_empty(), "sounds with no media: {missing:?}");
    }

    #[test]
    fn accepts_plain_name() {
        assert_eq!(sanitize_mod_name("my_sounds").as_deref(), Ok("my_sounds"));
    }

    #[test]
    fn trims_whitespace() {
        assert_eq!(sanitize_mod_name("  hits  ").as_deref(), Ok("hits"));
    }

    #[test]
    fn rejects_empty() {
        assert!(sanitize_mod_name("").is_err());
        assert!(sanitize_mod_name("   ").is_err());
    }

    #[test]
    fn rejects_path_separators() {
        assert!(sanitize_mod_name("evil/name").is_err());
        assert!(sanitize_mod_name("evil\\name").is_err());
    }

    #[test]
    fn rejects_parent_traversal() {
        assert!(sanitize_mod_name("..").is_err());
        assert!(sanitize_mod_name("../etc").is_err());
        assert!(sanitize_mod_name("foo..bar").is_err());
    }

    #[test]
    fn rejects_windows_reserved_chars() {
        for c in [':', '*', '?', '"', '<', '>', '|'] {
            let name = format!("foo{c}bar");
            assert!(sanitize_mod_name(&name).is_err(), "should reject {c}");
        }
    }

    #[test]
    fn rejects_control_chars() {
        assert!(sanitize_mod_name("foo\nbar").is_err());
        assert!(sanitize_mod_name("foo\0bar").is_err());
    }
}

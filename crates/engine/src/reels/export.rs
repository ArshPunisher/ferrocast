//! Reel MP4 export and single-frame PNG rendering via FFmpeg.
//!
//! All intermediate ASS, font, and baked 3D LUT files are written inside a private per-job
//! directory ([`crate::clips::edit::private_work_dir`]) under plain generated names — user-supplied
//! filenames never reach FFmpeg's filter string.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::ass::{FontKey, ResolvedFonts, render_ass};
use super::doc::{FontKind, Ms, ReelDoc};
use super::graph::{
    GraphAssets, GraphOptions, ResolvedInputs, VideoEncoder, build_export_args, build_frame_args, build_graph,
};
use super::lut::{CubeLut, bake_cube, is_identity};
use crate::EngineError;
use crate::clips::edit::private_work_dir;
use crate::clips::jobs::{JobCtx, ffmpeg_trouble_from, hidden, is_cancelled, run_ffmpeg};
use crate::clips::open_plain;

/// Maximum font binary size staged into a render work directory (20 MiB).
const MAX_FONT_BYTES: u64 = 20 * 1024 * 1024;
/// Timeout for rendering a single preview frame.
const FRAME_LIMIT: Duration = Duration::from_secs(60);

/// Caller options for exporting a reel or rendering a preview frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExportOptions {
    /// Output height in pixels (`1920`, `1280`, or `None` to keep `doc.canvas.h`).
    pub height: Option<u32>,
    /// Output frame rate (`30`, `60`, or `None` to keep `doc.canvas.fps`).
    pub fps: Option<u32>,
    /// Skip hardware encoding (`h264_videotoolbox`) and encode directly with `libx264`.
    pub force_software: bool,
}

fn bad_asset(code: &'static str, message: impl Into<String>, hint: &str) -> EngineError {
    EngineError::Refused { status: 422, code, message: message.into(), hint: hint.into(), retry_after: None }
}

fn is_disk_full(e: &EngineError) -> bool {
    matches!(e, EngineError::Refused { code: "disk_full", .. })
}

pub(super) async fn stage_assets(
    doc: &ReelDoc,
    resolved: &ResolvedInputs,
    work_dir: &Path,
) -> Result<GraphAssets, EngineError> {
    let mut ass_fonts = ResolvedFonts::new();
    let mut assets = GraphAssets::default();

    // Stage resolved font binaries into `work_dir/fonts/f<N>.<ext>` under plain names.
    let fonts_sub = work_dir.join("fonts");
    let mut staged_paths: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut font_seq = 0usize;

    for (key, rf) in &resolved.fonts {
        let mut family = rf.family.clone();
        if let Some(font_path) = &rf.path {
            if !staged_paths.contains_key(font_path) {
                let p = font_path.clone();
                let (ext, name, bytes) = tokio::task::spawn_blocking(move || -> Result<_, EngineError> {
                    let file = open_plain(&p).map_err(|_| {
                        bad_asset(
                            "bad_font",
                            "A font file couldn't be opened safely.",
                            "Re-import or reinstall the font.",
                        )
                    })?;
                    let len = file
                        .metadata()
                        .map_err(|_| {
                            bad_asset(
                                "bad_font",
                                "A font file couldn't be inspected.",
                                "Re-import or reinstall the font.",
                            )
                        })?
                        .len();
                    if len > MAX_FONT_BYTES {
                        return Err(bad_asset(
                            "bad_font",
                            "A font file is larger than 20 MB.",
                            "Use a smaller font file.",
                        ));
                    }
                    let mut bytes = Vec::with_capacity((len as usize).min(MAX_FONT_BYTES as usize));
                    file.take(MAX_FONT_BYTES + 1).read_to_end(&mut bytes).map_err(|_| {
                        bad_asset("bad_font", "Couldn't read a font file.", "Re-import or reinstall the font.")
                    })?;
                    if bytes.len() as u64 > MAX_FONT_BYTES {
                        return Err(bad_asset(
                            "bad_font",
                            "A font file is larger than 20 MB.",
                            "Use a smaller font file.",
                        ));
                    }
                    let families = ferrocore::fonts::font_families_from_bytes(&bytes).ok_or_else(|| {
                        bad_asset(
                            "bad_font",
                            "That font file isn't a valid TTF, OTF, or TTC font.",
                            "Use a TTF or OTF font.",
                        )
                    })?;
                    let ext = match bytes.get(0..4) {
                        Some(b"OTTO") => "otf",
                        Some(b"ttcf") => "ttc",
                        _ => "ttf",
                    };
                    // The name goes into the subtitle file, where these would split or start a tag.
                    let usable =
                        |n: &String| !n.trim().is_empty() && !n.chars().any(|c| c.is_control() || ",{}\\".contains(c));
                    let name = super::media::ass_name(&bytes)
                        .filter(usable)
                        .or_else(|| families.into_iter().next().filter(usable))
                        .ok_or_else(|| {
                            bad_asset("bad_font", "That font's name can't be used.", "Pick another font.")
                        })?;
                    Ok((ext, name, bytes))
                })
                .await
                .map_err(|e| EngineError::Internal(e.to_string()))??;

                if staged_paths.is_empty() {
                    tokio::fs::create_dir_all(&fonts_sub).await.map_err(|e| EngineError::Internal(e.to_string()))?;
                }
                let plain = format!("f{font_seq}.{ext}");
                font_seq += 1;
                tokio::fs::write(fonts_sub.join(&plain), &bytes)
                    .await
                    .map_err(|e| EngineError::Internal(e.to_string()))?;
                staged_paths.insert(font_path.clone(), name);
            }
            if family.trim().is_empty()
                && let Some(detected) = staged_paths.get(font_path)
            {
                family = detected.clone();
            }
        }
        let kind = match key.kind {
            0 => FontKind::Builtin,
            1 => FontKind::Import,
            _ => FontKind::Pack,
        };
        let fref = super::doc::FontRef { kind, name: key.name.clone() };
        ass_fonts.insert(&fref, family);
    }

    if !staged_paths.is_empty() {
        assets.fonts_dir = Some("fonts".to_string());
    }

    // Also validate every FontRef referenced in the document is clean (Builtin defaults to its name).
    let has_captions = doc.captions.as_ref().is_some_and(|c| c.on && !c.words.is_empty());
    if !doc.texts.is_empty() || has_captions {
        let ass_content = render_ass(doc, &ass_fonts);
        tokio::fs::write(work_dir.join("subs.ass"), ass_content.as_bytes())
            .await
            .map_err(|e| EngineError::Internal(e.to_string()))?;
        assets.ass_file = Some("subs.ass".to_string());
    }

    // Parse look LUTs (strictly) and bake combined 33-point .cube files under plain names.
    for (si, seg) in doc.main.iter().enumerate() {
        let Some(colour) = &seg.colour else { continue };
        let look = if let Some(look_ref) = &colour.look {
            let lkey = ResolvedInputs::lut_key(look_ref.kind, &look_ref.name);
            let lut_path = resolved
                .luts
                .get(&lkey)
                .ok_or_else(|| {
                    bad_asset(
                        "missing_lut",
                        "A colour look used by this reel isn't installed.",
                        "Install the look pack or choose another look.",
                    )
                })?
                .clone();
            let parsed = tokio::task::spawn_blocking(move || CubeLut::read_file(&lut_path))
                .await
                .map_err(|e| EngineError::Internal(e.to_string()))??;
            Some(parsed)
        } else {
            None
        };

        if !is_identity(colour) {
            let baked = bake_cube(look.as_ref(), colour);
            let name = format!("lut_{si}.cube");
            tokio::fs::write(work_dir.join(&name), baked.as_bytes())
                .await
                .map_err(|e| EngineError::Internal(e.to_string()))?;
            assets.segment_luts.insert(si, name);
        }
    }

    Ok(assets)
}

/// A graph longer than this goes in a file: Windows takes 32767 characters on a command line.
const INLINE_GRAPH: usize = 20_000;

/// The option that reads the graph from a file. FFmpeg 7 brought `-/filter_complex` and 8 dropped
/// `-filter_complex_script`, which is all that 6 knows.
fn graph_file_option(version: &str) -> &'static str {
    let number = version.strip_prefix("ffmpeg version ").unwrap_or_default().trim_start_matches('n');
    let major = number.split('.').next().and_then(|m| m.parse::<u32>().ok());
    if major.is_some_and(|m| m < 7) { "-filter_complex_script" } else { "-/filter_complex" }
}

/// Moves a long filter graph out of `args` into a file in the work folder.
async fn graph_from_file(ffmpeg: &Path, args: &mut [OsString], work_dir: &Path) -> Result<(), EngineError> {
    let Some(at) = args.iter().position(|a| a == "-filter_complex") else { return Ok(()) };
    if args.get(at + 1).is_none_or(|g| g.len() <= INLINE_GRAPH) {
        return Ok(());
    }
    tokio::fs::write(work_dir.join("graph.txt"), args[at + 1].as_encoded_bytes())
        .await
        .map_err(|e| EngineError::Internal(e.to_string()))?;
    let mut cmd = hidden(ffmpeg);
    cmd.arg("-version").kill_on_drop(true);
    let version = match tokio::time::timeout(FRAME_LIMIT, cmd.output()).await {
        Ok(Ok(o)) => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => return Err(bad_asset("ffmpeg_failed", "FFmpeg didn't start.", "Check FFmpeg in Settings.")),
    };
    args[at] = graph_file_option(&version).into();
    args[at + 1] = "graph.txt".into();
    Ok(())
}

/// Validates every resolved input path is a plain existing regular file before spawning FFmpeg.
fn verify_resolved_media(resolved: &ResolvedInputs) -> Result<(), EngineError> {
    for (id, media) in &resolved.media {
        open_plain(&media.path).map_err(|_| {
            bad_asset(
                "missing_media",
                format!("A file used by this reel (\"{id}\") can't be opened."),
                "Check the file still exists and is a regular file.",
            )
        })?;
    }
    Ok(())
}

/// Exports `doc` to `out` (written via `part` using [`run_ffmpeg`]) inside a private work dir.
pub async fn render_reel(
    ctx: &JobCtx,
    ffmpeg: &Path,
    doc: &ReelDoc,
    resolved: &ResolvedInputs,
    options: ExportOptions,
    part: &Path,
    out: &Path,
) -> Result<(), EngineError> {
    doc.validate().map_err(EngineError::Invalid)?;
    let r_clone = resolved.clone();
    tokio::task::spawn_blocking(move || verify_resolved_media(&r_clone))
        .await
        .map_err(|e| EngineError::Internal(e.to_string()))??;

    let work = private_work_dir().map_err(|e| EngineError::Internal(e.to_string()))?;
    let assets = stage_assets(doc, resolved, work.path()).await?;
    let built = build_graph(
        doc,
        resolved,
        &assets,
        GraphOptions { height: options.height, fps: options.fps, video_only: false },
    )?;

    if cfg!(target_os = "macos") && !options.force_software {
        let mut vt_args = build_export_args(&built, VideoEncoder::VideoToolbox, part);
        graph_from_file(ffmpeg, &mut vt_args, work.path()).await?;
        match run_ffmpeg(ctx, ffmpeg, vt_args, built.total_ms, part, out, Some(work.path())).await {
            Ok(()) => return Ok(()),
            Err(e) if !is_cancelled(&e) && !is_disk_full(&e) => {
                tracing::info!(error = %e, "h264_videotoolbox export failed, falling back to libx264");
            }
            Err(e) => return Err(e),
        }
    }

    let mut x264_args = build_export_args(&built, VideoEncoder::Libx264, part);
    graph_from_file(ffmpeg, &mut x264_args, work.path()).await?;
    run_ffmpeg(ctx, ffmpeg, x264_args, built.total_ms, part, out, Some(work.path())).await
}

/// Renders one PNG frame at timeline timestamp `at` (ms) through the same video filter graph.
pub async fn render_frame(
    ffmpeg: &Path,
    doc: &ReelDoc,
    resolved: &ResolvedInputs,
    options: ExportOptions,
    at: Ms,
) -> Result<Vec<u8>, EngineError> {
    doc.validate().map_err(EngineError::Invalid)?;
    let r_clone = resolved.clone();
    tokio::task::spawn_blocking(move || verify_resolved_media(&r_clone))
        .await
        .map_err(|e| EngineError::Internal(e.to_string()))??;

    let work = private_work_dir().map_err(|e| EngineError::Internal(e.to_string()))?;
    let assets = stage_assets(doc, resolved, work.path()).await?;
    let built = build_graph(
        doc,
        resolved,
        &assets,
        GraphOptions { height: options.height, fps: options.fps, video_only: true },
    )?;

    let mut args = build_frame_args(&built, at);
    graph_from_file(ffmpeg, &mut args, work.path()).await?;
    let mut cmd = hidden(ffmpeg);
    cmd.args(args)
        .current_dir(work.path())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let out = match tokio::time::timeout(FRAME_LIMIT, cmd.output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            return Err(bad_asset("ffmpeg_failed", format!("FFmpeg didn't start: {e}."), "Check FFmpeg in Settings."));
        }
        Err(_) => {
            return Err(bad_asset(
                "ffmpeg_slow",
                "Rendering that preview frame took too long.",
                "Try again in a moment.",
            ));
        }
    };

    if !out.status.success() || !out.stdout.starts_with(b"\x89PNG\r\n\x1a\n") {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(ffmpeg_trouble_from(&stderr));
    }
    Ok(out.stdout)
}

/// Convenience helper for callers to build a [`FontKey`] from a [`super::doc::FontRef`].
pub fn font_key(font: &super::doc::FontRef) -> FontKey {
    FontKey::from_ref(font)
}

#[cfg(test)]
mod tests {
    use super::{graph_file_option, graph_from_file};

    #[tokio::test]
    async fn only_a_long_graph_goes_in_a_file() {
        let Some(ffmpeg) = std::env::var_os("FERROCAST_TEST_FFMPEG") else { return };
        let dir = tempfile::tempdir().unwrap();
        for (length, inline) in [(100, true), (30_000, false)] {
            let mut args = ["-filter_complex".into(), "x".repeat(length).into()];
            graph_from_file(ffmpeg.as_ref(), &mut args, dir.path()).await.unwrap();
            assert_eq!(args[0] == "-filter_complex", inline);
        }
        assert_eq!(std::fs::metadata(dir.path().join("graph.txt")).unwrap().len(), 30_000);
    }

    #[test]
    fn each_ffmpeg_is_asked_in_the_words_it_knows() {
        assert_eq!(graph_file_option("ffmpeg version 6.0 Copyright"), "-filter_complex_script");
        assert_eq!(graph_file_option("ffmpeg version n6.1.1-3 Copyright"), "-filter_complex_script");
        for newer in ["ffmpeg version 9.1 Copyright", "ffmpeg version n8.0 x", "ffmpeg version N-1234-g1 x"] {
            assert_eq!(graph_file_option(newer), "-/filter_complex", "{newer}");
        }
    }
}

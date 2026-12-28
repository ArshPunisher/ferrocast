use std::io::Write as _;

use super::*;

const LOOK: &[u8] = b"LUT_3D_SIZE 2\n";

fn asset(path: &str, kind: &str, bytes: &[u8]) -> serde_json::Value {
    let sha = hex_bytes(&sha2::Sha256::digest(bytes));
    serde_json::json!({ "path": path, "kind": kind, "title": "One", "bytes": bytes.len(), "sha256": sha, "licence": "CC0" })
}

fn pack() -> CatalogPack {
    CatalogPack {
        id: "looks".into(),
        name: "Looks".into(),
        version: "1".into(),
        file: "looks-1.ferroreel".into(),
        bytes: 1,
        sha256: String::new(),
        counts: BTreeMap::new(),
        about: String::new(),
        licences: Vec::new(),
    }
}

/// Unpacks a zip with these files and this index.
fn tried(assets: Vec<serde_json::Value>, files: &[(&str, &[u8])]) -> (tempfile::TempDir, Result<(), EngineError>) {
    let dir = tempfile::tempdir().unwrap();
    let zip_at = dir.path().join("p.part");
    let mut z = zip::ZipWriter::new(std::fs::File::create(&zip_at).unwrap());
    let o = zip::write::SimpleFileOptions::default();
    z.start_file("pack.json", o).unwrap();
    let index = serde_json::json!({ "id": "looks", "name": "Looks", "version": "1", "assets": assets });
    z.write_all(index.to_string().as_bytes()).unwrap();
    for (name, bytes) in files {
        z.start_file(*name, o).unwrap();
        z.write_all(bytes).unwrap();
    }
    z.finish().unwrap();
    let r = unpack(&zip_at, &pack(), &dir.path().join("out"));
    (dir, r)
}

#[test]
fn a_whole_pack_is_unpacked_and_replaces_the_old_one() {
    let (dir, r) =
        tried(vec![asset("looks/warm.cube", "look", LOOK)], &[("looks/warm.cube", LOOK), ("extra.sh", b"rm")]);
    r.unwrap();
    let (out, place) = (dir.path().join("out"), dir.path().join("looks"));
    assert!(!out.join("extra.sh").exists());
    std::fs::create_dir(&place).unwrap();
    std::fs::write(place.join("old"), "x").unwrap();
    put(&out, &place).unwrap();
    assert!(!place.join("old").exists() && !out.exists() && !dir.path().join("looks.old").exists());
    let v = view(&pack(), dir.path());
    assert_eq!((v.state, v.assets.len()), (PackState::Installed, 1));
    let newer = CatalogPack { version: "2".into(), ..pack() };
    assert_eq!(view(&newer, dir.path()).state, PackState::Update);
    assert_eq!(view(&CatalogPack { id: "sounds".into(), ..pack() }, dir.path()).state, PackState::None);
}

#[test]
fn anything_else_is_refused() {
    let good = || asset("a.cube", "look", LOOK);
    let mut long = good();
    long["bytes"] = 5.into();
    let up = asset("../a.cube", "look", LOOK);
    let deep = asset("a/b/c/d/e.cube", "look", LOOK);
    let script = asset("a.html", "sticker", LOOK);
    let two = asset("A.cube", "look", LOOK);
    for (what, list, bytes) in [
        ("changed", vec![good()], &b"LUT_3D_SIZE 3\n"[..]),
        ("longer than listed", vec![long], LOOK),
        ("outside", vec![up], LOOK),
        ("too deep", vec![deep], LOOK),
        ("a page", vec![script], LOOK),
        ("twice", vec![good(), two], LOOK),
    ] {
        let name = list[0]["path"].as_str().unwrap().to_string();
        let (_dir, r) = tried(list, &[(&name, bytes)]);
        assert!(matches!(r, Err(EngineError::Refused { code: "pack_damaged", .. })), "{what}: {r:?}");
    }
    let (_dir, r) = tried(vec![good()], &[]);
    assert!(r.is_err());
}

#[test]
fn the_list_in_the_app_can_be_used() {
    let list: Catalog = serde_json::from_str(CATALOG).unwrap();
    let src = Source { url: FROM.into(), keys: Vec::new(), local: false };
    let mut ids = HashSet::new();
    for p in &list.packs {
        assert!(ids.insert(&p.id) && plain_name(&p.id).is_ok(), "{}", p.id);
        assert!(file_url(&format!("{FROM}{}", p.file), &src).is_some(), "{}", p.file);
        assert!(p.sha256.len() == 64 && p.bytes > 0 && p.bytes < MAX_PACK, "{}", p.id);
    }
}

#[test]
fn a_pack_set_aside_by_a_stopped_install_comes_back() {
    let dir = tempfile::tempdir().unwrap();
    let place = dir.path().join("looks");
    std::fs::create_dir(dir.path().join("looks.old")).unwrap();
    recover(&place);
    assert!(place.is_dir() && !dir.path().join("looks.old").exists());

    // The same when the next install fails before anything asked for it.
    std::fs::rename(&place, dir.path().join("looks.old")).unwrap();
    assert!(put(&dir.path().join("not-there"), &place).is_err());
    assert!(place.is_dir());
}

#[test]
fn a_damaged_zip_is_the_downloads_fault_not_the_disks() {
    let dir = tempfile::tempdir().unwrap();
    let zip_at = dir.path().join("p.part");
    let mut z = zip::ZipWriter::new(std::fs::File::create(&zip_at).unwrap());
    let o = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    z.start_file("pack.json", o).unwrap();
    z.write_all(br#"{"id":"looks"}"#).unwrap();
    z.finish().unwrap();
    let mut bytes = std::fs::read(&zip_at).unwrap();
    let at = bytes.windows(5).position(|w| w == b"looks").unwrap();
    bytes[at] = b'b';
    std::fs::write(&zip_at, bytes).unwrap();
    let r = unpack(&zip_at, &pack(), &dir.path().join("out"));
    assert!(matches!(r, Err(EngineError::Refused { code: "pack_damaged", .. })), "{r:?}");
}

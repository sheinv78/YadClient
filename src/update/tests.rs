use super::*;
use serde_json::json;

const HASH: &str = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

fn release() -> Release {
    serde_json::from_value(json!({
        "tag_name": "v0.4.16", "draft": false, "prerelease": false,
        "assets": [
            {"name": "YadClient-0.4.16-x64-en-US.exe", "size": 3, "digest": HASH},
            {"name": "YadClient-0.4.16-x64.exe", "size": 3, "digest": HASH}
        ]
    }))
    .unwrap()
}

#[test]
fn selects_newer_stable_versions_and_the_matching_language() -> Result<()> {
    for (language, name) in [
        (Language::Ru, "YadClient-0.4.16-x64.exe"),
        (Language::En, "YadClient-0.4.16-x64-en-US.exe"),
    ] {
        assert_eq!(
            release().select("0.4.9", language)?.unwrap().asset.name,
            name
        );
        assert!(release().select("0.4.16", language)?.is_none());
        assert!(release().select("0.10.0", language)?.is_none());
    }
    let mut preview = release();
    preview.prerelease = true;
    assert!(preview.select("0.4.15", Language::Ru)?.is_none());
    let mut draft = release();
    draft.draft = true;
    assert!(draft.select("0.4.15", Language::Ru)?.is_none());
    for tag in ["v0.4.16/other", "v0.4", "v00.4.16", "v0.4.16-rc1"] {
        let mut invalid = release();
        invalid.tag_name = tag.into();
        assert!(invalid.select("0.4.15", Language::Ru).is_err());
    }
    Ok(())
}

#[test]
fn missing_assets_and_digests_fail_closed() {
    let mut missing = release();
    missing.assets.pop();
    assert!(missing.select("0.4.15", Language::Ru).is_err());
    let mut invalid = release();
    invalid.assets[1].digest = None;
    assert!(invalid.select("0.4.15", Language::Ru).is_err());
}

#[test]
fn only_complete_verified_bytes_can_be_launched() -> Result<()> {
    let directory = std::env::temp_dir().join(crate::journal::unique_id()?);
    let update = release().select("0.4.15", Language::Ru)?.unwrap();
    for bytes in [b"ab".as_slice(), b"abcd", b"xyz"] {
        assert!(update.stage(bytes, &directory).is_err());
    }
    assert!(!directory.exists());
    let setup = update.stage(b"abc".as_slice(), &directory)?;
    assert_eq!(fs::read(&setup.path)?, b"abc");
    assert!(File::create(&setup.path).is_err());
    drop(setup);
    fs::remove_dir_all(directory)?;
    Ok(())
}

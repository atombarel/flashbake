//! Export encodings: layer transcoding, timestamp rewriting, manifest media
//! types and annotation scoping.
use super::*;
use crate::cli::{Action, Cli};
use clap::Parser;
use std::io::{Read, Write};
use tempfile::TempDir;

struct Lab {
    _dir: TempDir,
    store: Store,
}

fn lab() -> Lab {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::locked_in(dir.path(), false).unwrap();
    Lab { _dir: dir, store }
}

fn options(args: &[&str]) -> Build {
    let cli = Cli::try_parse_from(["flashbake", "build", "."].iter().chain(args)).unwrap();
    let Action::Build(build) = cli.command else {
        unreachable!()
    };
    *build
}

fn tar_bytes(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
    let mut archive = tar::Builder::new(Vec::new());
    build(&mut archive);
    archive.into_inner().unwrap()
}

fn file(archive: &mut tar::Builder<Vec<u8>>, name: &str, data: &[u8], mtime: u64) {
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Regular);
    h.set_mode(0o644);
    h.set_size(data.len() as u64);
    h.set_mtime(mtime);
    archive.append_data(&mut h, name, data).unwrap();
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn decoded(store: &Store, d: &Descriptor) -> Vec<u8> {
    let mut out = Vec::new();
    store.reader(d).unwrap().read_to_end(&mut out).unwrap();
    out
}

fn diff_id(data: &[u8]) -> String {
    format!("sha256:{}", crate::store::hash(data))
}

/// An image whose first `source` layers came from the base.
fn image(layers: Vec<Descriptor>, diff_ids: Vec<String>, source: usize) -> Image {
    let mut image = Image::empty(&"linux/amd64".parse().unwrap());
    image.config["rootfs"]["diff_ids"] = json!(diff_ids);
    image.config["history"] =
        json!([{"created_by":"base","created":"2001-01-01T00:00:00Z"},{"created_by":"new"}]);
    image.layers = layers;
    image.source_layers = source;
    image.docker_layers = usize::MAX;
    image
}

fn export(compression: &str) -> Export {
    Export {
        compression: compression.into(),
        gzip_level: (compression == "gzip").then_some(crate::cli::DEFAULT_GZIP_LEVEL),
        ..Default::default()
    }
}

// --- timestamps -----------------------------------------------------------------

#[test]
fn timestamps_are_rfc3339_utc() {
    assert_eq!(timestamp(0).unwrap(), "1970-01-01T00:00:00Z");
    assert_eq!(timestamp(1_700_000_000).unwrap(), "2023-11-14T22:13:20Z");
    assert_eq!(timestamp(253_402_207_200).unwrap(), "9999-12-30T22:00:00Z");
    assert!(timestamp(253_402_207_201).is_err(), "beyond the jiff range");
    assert!(timestamp(u64::MAX).is_err(), "beyond i64");
}

#[test]
fn source_date_epoch_build_argument() {
    let epoch_of = |value: &str| epoch(&options(&["--build-arg", value]));
    assert_eq!(epoch_of("SOURCE_DATE_EPOCH=42").unwrap(), Some(42));
    assert_eq!(epoch_of("SOURCE_DATE_EPOCH=0").unwrap(), Some(0));
    for bad in [
        "SOURCE_DATE_EPOCH=",
        "SOURCE_DATE_EPOCH=-1",
        "SOURCE_DATE_EPOCH=1.5",
    ] {
        assert_eq!(
            epoch_of(bad).unwrap_err().to_string(),
            "invalid SOURCE_DATE_EPOCH",
            "{bad}"
        );
    }
    assert!(epoch_of("SOURCE_DATE_EPOCH=253402207201").is_err());
}

// --- manifests --------------------------------------------------------------------

fn layer_of(media: &str) -> Descriptor {
    Descriptor {
        media_type: media.into(),
        digest: format!("sha256:{}", "0".repeat(64)),
        size: 0,
        extra: Default::default(),
    }
}

#[test]
fn manifest_layer_media_types() {
    let lab = lab();
    let config = lab.store.put(CONFIG, b"{}").unwrap();
    let inputs = [
        format!("{LAYER}+gzip"),
        LAYER.to_owned(),
        format!("{DOCKER_LAYER}.gzip"),
        "application/vnd.docker.image.rootfs.foreign.diff.tar.gzip".to_owned(),
        "application/vnd.oci.image.layer.nondistributable.v1.tar".to_owned(),
    ];
    let layers: Vec<_> = inputs.iter().map(|m| layer_of(m)).collect();
    let media =
        |c: &Committed| -> Vec<String> { c.layers.iter().map(|d| d.media_type.clone()).collect() };

    let oci = document(
        &lab.store,
        config.clone(),
        layers.clone(),
        true,
        &BTreeMap::new(),
    )
    .unwrap();
    assert_eq!(oci.manifest.media_type, MANIFEST);
    assert_eq!(oci.config.media_type, CONFIG);
    assert_eq!(
        media(&oci),
        [
            format!("{LAYER}+gzip"),
            LAYER.to_owned(),
            format!("{LAYER}+gzip"),
            "application/vnd.oci.image.layer.nondistributable.v1.tar+gzip".into(),
            "application/vnd.oci.image.layer.nondistributable.v1.tar".into(),
        ]
    );

    let docker = document(&lab.store, config, layers, false, &BTreeMap::new()).unwrap();
    assert_eq!(docker.manifest.media_type, DOCKER_MANIFEST);
    assert_eq!(docker.config.media_type, DOCKER_CONFIG);
    assert_eq!(
        media(&docker),
        [
            format!("{DOCKER_LAYER}.gzip"),
            DOCKER_LAYER.to_owned(),
            format!("{DOCKER_LAYER}.gzip"),
            "application/vnd.docker.image.rootfs.foreign.diff.tar.gzip".into(),
            "application/vnd.docker.image.rootfs.foreign.diff.tar".into(),
        ]
    );
    let body: Value = serde_json::from_slice(&lab.store.read(&docker.manifest).unwrap()).unwrap();
    assert_eq!(body["schemaVersion"], 2);
    assert_eq!(body["mediaType"], DOCKER_MANIFEST);
    assert!(body.get("annotations").is_none());
}

#[test]
fn zstd_layers_need_oci_manifests() {
    let lab = lab();
    let config = lab.store.put(CONFIG, b"{}").unwrap();
    let zstd = vec![layer_of(&format!("{LAYER}+zstd"))];
    let oci = document(
        &lab.store,
        config.clone(),
        zstd.clone(),
        true,
        &BTreeMap::new(),
    )
    .unwrap();
    assert_eq!(oci.layers[0].media_type, format!("{LAYER}+zstd"));
    let err = document(&lab.store, config, zstd, false, &BTreeMap::new()).unwrap_err();
    assert!(err.to_string().starts_with("Docker schema 2 requires gzip"));
}

#[test]
fn unknown_layer_media_type_is_rejected() {
    let lab = lab();
    let config = lab.store.put(CONFIG, b"{}").unwrap();
    let err = document(
        &lab.store,
        config,
        vec![layer_of("application/octet-stream")],
        true,
        &BTreeMap::new(),
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "unknown layer media type application/octet-stream"
    );
}

#[test]
fn manifest_annotations_are_written_into_the_body() {
    let lab = lab();
    let config = lab.store.put(CONFIG, b"{}").unwrap();
    let annotations = BTreeMap::from([("org.example.k".to_owned(), "v".to_owned())]);
    let c = document(&lab.store, config, vec![], true, &annotations).unwrap();
    let body: Value = serde_json::from_slice(&lab.store.read(&c.manifest).unwrap()).unwrap();
    assert_eq!(body["annotations"], json!({"org.example.k":"v"}));
    assert_eq!(body["layers"], json!([]));
}

#[test]
fn media_type_conversion_switches_manifest_flavor() {
    let lab = lab();
    let config = lab
        .store
        .put(CONFIG, br#"{"os":"linux","architecture":"amd64"}"#)
        .unwrap();
    let annotations = BTreeMap::from([("a".to_owned(), "1".to_owned())]);
    let layers = vec![layer_of(&format!("{LAYER}+gzip"))];
    let oci = document(&lab.store, config, layers, true, &annotations).unwrap();
    let bundle = Bundle::single(oci);

    let docker = media_types(&lab.store, &bundle, false).unwrap();
    let member = &docker.manifests[0];
    assert_eq!(member.manifest.media_type, DOCKER_MANIFEST);
    assert_eq!(member.layers[0].media_type, format!("{DOCKER_LAYER}.gzip"));
    let body: Value = serde_json::from_slice(&lab.store.read(&member.manifest).unwrap()).unwrap();
    assert!(
        body.get("annotations").is_none(),
        "Docker manifests drop them"
    );

    let back = media_types(&lab.store, &docker, true).unwrap();
    assert_eq!(back.manifests[0].manifest.media_type, MANIFEST);
    assert_eq!(
        back.manifests[0].layers[0].media_type,
        format!("{LAYER}+gzip")
    );
}

#[test]
fn media_type_conversion_keeps_oci_annotations() {
    let lab = lab();
    let config = lab
        .store
        .put(CONFIG, br#"{"os":"linux","architecture":"amd64"}"#)
        .unwrap();
    let annotations = BTreeMap::from([("a".to_owned(), "1".to_owned())]);
    let oci = document(&lab.store, config, vec![], true, &annotations).unwrap();
    let again = media_types(&lab.store, &Bundle::single(oci), true).unwrap();
    let body: Value =
        serde_json::from_slice(&lab.store.read(&again.manifests[0].manifest).unwrap()).unwrap();
    assert_eq!(body["annotations"], json!({"a":"1"}));
}

#[test]
fn media_type_conversion_refuses_attestations() {
    let lab = lab();
    let config = lab.store.put(CONFIG, b"{}").unwrap();
    let mut member = document(&lab.store, config, vec![], true, &BTreeMap::new()).unwrap();
    member.manifest.extra.insert(
        "platform".into(),
        json!({"os":"unknown","architecture":"unknown"}),
    );
    let err = media_types(&lab.store, &Bundle::single(member), false)
        .err()
        .unwrap();
    assert_eq!(
        err.to_string(),
        "media type conversion would invalidate attestations"
    );
}

// --- annotations ------------------------------------------------------------------

#[track_caller]
fn scoped(args: &[&str], scope: &str, platform: Option<&str>) -> Result<BTreeMap<String, String>> {
    let mut all = vec![];
    for a in args {
        all.extend(["--annotation", a]);
    }
    let platform = platform.map(|p| p.parse::<Platform>().unwrap());
    annotations(&options(&all), &Export::default(), scope, platform.as_ref())
}

#[test]
fn annotation_scopes() {
    let args = [
        "plain=1",
        "index:idx=2",
        "manifest,index:both=3",
        "manifest-descriptor:desc=4",
        "index-descriptor:root=5",
        "with=equals=sign",
    ];
    let map = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    };
    assert_eq!(
        scoped(&args, "manifest", None).unwrap(),
        map(&[("plain", "1"), ("both", "3"), ("with", "equals=sign")])
    );
    assert_eq!(
        scoped(&args, "index", None).unwrap(),
        map(&[("idx", "2"), ("both", "3")])
    );
    assert_eq!(
        scoped(&args, "manifest-descriptor", None).unwrap(),
        map(&[("desc", "4")])
    );
    assert_eq!(
        scoped(&args, "index-descriptor", None).unwrap(),
        map(&[("root", "5")])
    );
}

#[test]
fn annotation_platform_selectors() {
    let args = ["manifest[linux/arm64]:arm=1", "manifest[linux/amd64]:amd=1"];
    let keys = |platform| -> Vec<String> {
        scoped(&args, "manifest", platform)
            .unwrap()
            .into_keys()
            .collect()
    };
    assert_eq!(keys(Some("linux/arm64")), ["arm"]);
    assert_eq!(keys(Some("linux/amd64")), ["amd"]);
    assert_eq!(keys(Some("linux/s390x")), Vec::<String>::new());
    assert_eq!(keys(None), Vec::<String>::new(), "no platform, no match");
}

#[test]
fn annotation_errors() {
    for (arg, message) in [
        ("novalue", "annotations must use KEY=VALUE"),
        ("manifest:=v", "empty annotation key"),
        ("layer:k=v", "invalid annotation level layer"),
        (
            "manifest[linux/amd64:k=v",
            "invalid annotation platform selector",
        ),
    ] {
        assert_eq!(
            scoped(&[arg], "manifest", None).unwrap_err().to_string(),
            message,
            "{arg}"
        );
    }
    assert!(scoped(&["manifest[a/b/c/d]:k=v"], "manifest", None).is_err());
}

#[test]
fn annotations_require_oci_output() {
    let opts = options(&["--annotation", "k=v"]);
    let out = Export {
        oci: false,
        ..Default::default()
    };
    assert_eq!(
        annotations(&opts, &out, "manifest", None)
            .unwrap_err()
            .to_string(),
        "annotations require OCI media types"
    );
    // An annotation for another scope does not matter.
    assert!(annotations(&opts, &out, "index", None).unwrap().is_empty());
    let out = Export {
        annotations: vec!["index:e=1".into()],
        ..Default::default()
    };
    assert_eq!(
        annotations(&options(&[]), &out, "index", None).unwrap(),
        BTreeMap::from([("e".to_owned(), "1".to_owned())]),
        "export annotations are included"
    );
}

#[test]
fn bundle_places_annotations_by_scope() {
    let lab = lab();
    let opts = options(&[
        "--annotation",
        "manifest:m=1",
        "--annotation",
        "manifest-descriptor:md=2",
        "--annotation",
        "index:i=3",
        "--annotation",
        "index-descriptor:id=4",
        "--build-arg",
        "SOURCE_DATE_EPOCH=0",
    ]);
    let images = [Image::empty(&"linux/amd64".parse().unwrap())];
    let bundle = bundle(&lab.store, &images, &opts, &Export::default()).unwrap();
    assert_eq!(bundle.root.media_type, crate::store::INDEX);
    assert_eq!(bundle.root.extra["annotations"], json!({"id":"4"}));
    let index: Value = serde_json::from_slice(&lab.store.read(&bundle.root).unwrap()).unwrap();
    assert_eq!(
        index["annotations"],
        json!({"i":"3","org.opencontainers.image.created":"1970-01-01T00:00:00Z"})
    );
    assert_eq!(index["manifests"][0]["annotations"], json!({"md":"2"}));
    let member = &bundle.manifests[0];
    let manifest: Value =
        serde_json::from_slice(&lab.store.read(&member.manifest).unwrap()).unwrap();
    assert_eq!(manifest["annotations"], json!({"m":"1"}));
}

#[test]
fn single_image_without_annotations_is_a_bare_manifest() {
    let lab = lab();
    let images = [Image::empty(&"linux/amd64".parse().unwrap())];
    let docker = Export {
        oci: false,
        ..Default::default()
    };
    let bundle = bundle(&lab.store, &images, &options(&[]), &docker).unwrap();
    assert_eq!(bundle.root.media_type, DOCKER_MANIFEST);
    assert!(bundle.indexes.is_empty());
}

// --- layer conversion -------------------------------------------------------------

#[test]
fn epoch_sets_created_and_fills_missing_history_times() {
    let lab = lab();
    let original = image(vec![], vec![], 0);
    let out = convert(
        &lab.store,
        &original,
        &Export::default(),
        &Export::default(),
        Some(86_400),
    )
    .unwrap();
    assert_eq!(out.config["created"], "1970-01-02T00:00:00Z");
    assert_eq!(
        out.config["history"],
        json!([
            {"created_by":"base","created":"2001-01-01T00:00:00Z"},
            {"created_by":"new","created":"1970-01-02T00:00:00Z"}
        ])
    );
    let unchanged = convert(
        &lab.store,
        &original,
        &Export::default(),
        &Export::default(),
        None,
    )
    .unwrap();
    assert!(unchanged.config.get("created").is_none());
}

#[test]
fn only_new_layers_are_recompressed_for_a_new_encoding() {
    let lab = lab();
    let base_tar = tar_bytes(|a| file(a, "base", b"b", 1));
    let new_tar = tar_bytes(|a| file(a, "new", b"n", 1));
    let base = lab
        .store
        .put(&format!("{LAYER}+gzip"), &gzip(&base_tar))
        .unwrap();
    let new = lab
        .store
        .put(&format!("{LAYER}+gzip"), &gzip(&new_tar))
        .unwrap();
    let original = image(
        vec![base.clone(), new],
        vec![diff_id(&base_tar), diff_id(&new_tar)],
        1,
    );
    let out = convert(
        &lab.store,
        &original,
        &export("zstd"),
        &Export::default(),
        None,
    )
    .unwrap();
    assert_eq!(out.layers[0], base, "base layer is reused as is");
    assert_eq!(out.layers[1].media_type, format!("{LAYER}+zstd"));
    assert_eq!(decoded(&lab.store, &out.layers[1]), new_tar);
    assert_eq!(out.docker_layers, 1);
    assert_eq!(
        out.config["rootfs"]["diff_ids"], original.config["rootfs"]["diff_ids"],
        "transcoding keeps the uncompressed content"
    );
}

#[test]
fn same_encoding_reuses_every_layer() {
    let lab = lab();
    let data = tar_bytes(|a| file(a, "x", b"x", 1));
    let layer = lab
        .store
        .put(&format!("{LAYER}+gzip"), &gzip(&data))
        .unwrap();
    let original = image(vec![layer.clone()], vec![diff_id(&data)], 0);
    let out = convert(
        &lab.store,
        &original,
        &Export::default(),
        &Export::default(),
        None,
    )
    .unwrap();
    assert_eq!(out.layers, [layer]);
    assert_eq!(out.docker_layers, usize::MAX);
}

#[test]
fn uncompressed_export_decompresses_new_layers() {
    let lab = lab();
    let data = tar_bytes(|a| file(a, "x", b"payload", 1));
    let gz = lab
        .store
        .put(&format!("{LAYER}+gzip"), &gzip(&data))
        .unwrap();
    let original = image(vec![gz], vec![diff_id(&data)], 0);
    let out = convert(
        &lab.store,
        &original,
        &export("uncompressed"),
        &Export::default(),
        None,
    )
    .unwrap();
    assert_eq!(out.layers[0].media_type, LAYER);
    assert_eq!(lab.store.read(&out.layers[0]).unwrap(), data);
}

#[test]
fn forced_compression_converts_base_layers_too() {
    let lab = lab();
    let data = tar_bytes(|a| file(a, "x", b"x", 1));
    let plain = lab.store.put(LAYER, &data).unwrap();
    let original = image(vec![plain], vec![diff_id(&data)], 1);
    let out_spec = Export {
        force: true,
        ..Default::default()
    };
    let out = convert(&lab.store, &original, &out_spec, &Export::default(), None).unwrap();
    assert_eq!(out.layers[0].media_type, format!("{LAYER}+gzip"));
    assert_eq!(decoded(&lab.store, &out.layers[0]), data);
    assert_eq!(out.docker_layers, 0);
}

#[test]
fn large_layers_use_parallel_gzip() {
    let lab = lab();
    let big = vec![7u8; 2 * 1024 * 1024 + 1];
    let data = tar_bytes(|a| file(a, "big", &big, 1));
    let plain = lab.store.put(LAYER, &data).unwrap();
    let original = image(vec![plain], vec![diff_id(&data)], 0);
    let spec = Export {
        force: true,
        ..Default::default()
    };
    let out = convert(&lab.store, &original, &spec, &Export::default(), None).unwrap();
    assert_eq!(out.layers[0].media_type, format!("{LAYER}+gzip"));
    assert!(out.layers[0].size < data.len() as u64 / 10);
    assert_eq!(decoded(&lab.store, &out.layers[0]), data);
}

#[test]
fn rewrite_timestamp_requires_an_epoch() {
    let lab = lab();
    let data = tar_bytes(|a| file(a, "x", b"x", 1));
    let plain = lab.store.put(LAYER, &data).unwrap();
    let original = image(vec![plain], vec![diff_id(&data)], 0);
    let mut spec = export("uncompressed");
    spec.rewrite = true;
    let err = convert(&lab.store, &original, &spec, &Export::default(), None).unwrap_err();
    assert_eq!(
        format!("{err:#}"),
        "rewrite-timestamp requires SOURCE_DATE_EPOCH"
    );
}

#[test]
fn rewrite_timestamp_clamps_entries_and_keeps_other_metadata() {
    let lab = lab();
    let long = format!("dir/{}", "n".repeat(150));
    let data = tar_bytes(|a| {
        a.append_pax_extensions([
            ("mtime", b"1234567890.5".as_slice()),
            ("SCHILY.xattr.user.k", b"v".as_slice()),
        ])
        .unwrap();
        file(a, "attrs", b"a", 1_234_567_890);
        file(a, &long, b"long", 99);
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_mode(0o777);
        h.set_size(0);
        h.set_mtime(5);
        a.append_link(&mut h, "link", "attrs").unwrap();
    });
    let plain = lab.store.put(LAYER, &data).unwrap();
    let original = image(vec![plain], vec![diff_id(&data)], 0);
    let mut spec = export("uncompressed");
    spec.rewrite = true;
    let out = convert(&lab.store, &original, &spec, &Export::default(), Some(1000)).unwrap();
    let rewritten = lab.store.read(&out.layers[0]).unwrap();
    assert_eq!(
        out.config["rootfs"]["diff_ids"][0],
        json!(diff_id(&rewritten)),
        "rootfs follows the rewritten content"
    );
    let mut archive = tar::Archive::new(rewritten.as_slice());
    let mut seen = vec![];
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap().to_string_lossy().into_owned();
        assert_eq!(entry.header().mtime().unwrap(), 1000, "{path}");
        let pax: Vec<(String, Vec<u8>)> = match entry.pax_extensions().unwrap() {
            Some(list) => list
                .map(|e| {
                    let e = e.unwrap();
                    (e.key().unwrap().to_owned(), e.value_bytes().to_vec())
                })
                .collect(),
            None => vec![],
        };
        assert!(
            pax.iter().all(|(k, _)| k != "mtime"),
            "{path}: pax mtime dropped"
        );
        if path == "attrs" {
            assert!(pax.contains(&("SCHILY.xattr.user.k".into(), b"v".to_vec())));
        }
        let link = entry
            .link_name()
            .unwrap()
            .map(|l| l.to_string_lossy().into_owned());
        let mut body = Vec::new();
        entry.read_to_end(&mut body).unwrap();
        seen.push((path, link, body));
    }
    assert_eq!(
        seen,
        [
            ("attrs".to_owned(), None, b"a".to_vec()),
            (long, None, b"long".to_vec()),
            ("link".into(), Some("attrs".into()), vec![]),
        ]
    );
}

#[test]
fn rewrite_without_clamping_keeps_pax_times() {
    // An estargz layer is re-read without an epoch: pax times survive.
    let lab = lab();
    let data = tar_bytes(|a| {
        a.append_pax_extensions([("mtime", b"77.25".as_slice())])
            .unwrap();
        file(a, "f", b"x", 77);
    });
    let plain = lab.store.put(LAYER, &data).unwrap();
    let layer = rewrite(&lab.store, &plain, None).unwrap();
    let bytes = decoded(&lab.store, &layer.blob);
    let mut archive = tar::Archive::new(bytes.as_slice());
    let mut entry = archive.entries().unwrap().next().unwrap().unwrap();
    assert_eq!(entry.header().mtime().unwrap(), 77);
    let keys: Vec<String> = entry
        .pax_extensions()
        .unwrap()
        .unwrap()
        .map(|e| e.unwrap().key().unwrap().to_owned())
        .collect();
    assert_eq!(keys, ["mtime"]);
}

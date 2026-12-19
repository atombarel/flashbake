//! Unsigned in-toto statements attached to their platform manifest. Inputs
//! come from the solve, never from a recipe-supplied assertion of provenance.
use crate::{
    bundle::Bundle,
    cli::{self, Build},
    encoding,
    platform::Platform,
    rootfs,
    store::{self, Committed, Descriptor, Image, Store, hex_digest},
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Read,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use walkdir::WalkDir;

const SPDX: &str = "https://spdx.dev/Document";
const SLSA: &str = "https://slsa.dev/provenance/v1";
const STATEMENT: &str = "application/vnd.in-toto+json";
const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Debug, Default)]
pub struct Evidence {
    pub source: Option<String>,
    pub build_platform: Option<Platform>,
    pub recipe: String,
    pub materials: BTreeMap<String, String>,
}
impl Evidence {
    pub fn source(digest: &str) -> Self {
        Self {
            source: Some(digest.to_owned()),
            ..Self::default()
        }
    }
}
#[derive(Default)]
pub struct Options {
    pub provenance: Option<bool>,
    sbom: bool,
}
impl Options {
    pub fn enabled(&self) -> bool {
        self.sbom || self.provenance.is_some()
    }
    pub fn parse(opts: &Build) -> Result<Self> {
        let mut result = Self::default();
        for (kind, spec) in opts
            .provenance
            .iter()
            .map(|s| ("provenance", s))
            .chain(opts.sbom.iter().map(|s| ("sbom", s)))
            .chain(opts.attest.iter().map(|s| ("", s)))
        {
            let mut name = kind.to_owned();
            let mut enabled = true;
            let mut mode = None;
            for field in cli::options(spec)? {
                match field.as_str() {
                    "true" | "1" => {}
                    "false" | "0" => enabled = false,
                    _ => {
                        let (k, v) = field
                            .split_once('=')
                            .context("invalid attestation option")?;
                        match k {
                            "type" if kind.is_empty() => name = v.to_owned(),
                            "disabled" => enabled = !v.parse::<bool>()?,
                            "mode" if matches!(v, "min" | "max") => mode = Some(v == "max"),
                            _ => bail!("unsupported attestation option {k}"),
                        }
                    }
                }
            }
            match name.as_str() {
                "provenance" => result.provenance = enabled.then_some(mode.unwrap_or(false)),
                "sbom" if mode.is_none() => result.sbom = enabled,
                _ => bail!("expected an attestation of type sbom or provenance"),
            }
        }
        Ok(result)
    }
}

fn provenance(opts: &Build, image: &Image, max: bool) -> Result<Value> {
    let platform = Platform::from_config(&image.config, None)?;
    let mut params = json!({"platform":platform.to_string(),"target":opts.target});
    if max {
        // Report argument names, never host values, proxy URLs, secrets, or
        // arbitrary context paths. Material digests identify immutable input.
        let names = opts
            .args()
            .into_keys()
            .filter(|s| !s.to_ascii_uppercase().ends_with("_PROXY"))
            .collect::<Vec<_>>();
        params["buildArgumentNames"] = json!(names);
        params["network"] = json!(opts.network);
        params["noCache"] = json!(opts.no_cache);
        params["namedContexts"] = json!(
            opts.contexts
                .iter()
                .filter_map(|s| s.split_once('=').map(|p| p.0))
                .collect::<Vec<_>>()
        );
    }
    let mut deps =
        vec![json!({"uri":"urn:flashbake:dockerfile","digest":{"sha256":image.evidence.recipe}})];
    for (name, digest) in &image.evidence.materials {
        deps.push(json!({"uri":name,"digest":{"sha256":hex_digest(digest)?}}));
    }
    let mut definition = json!({
        "buildType": "urn:flashbake:dockerfile:v1",
        "externalParameters": params,
        "resolvedDependencies": deps
    });
    if max {
        let host = image
            .evidence
            .build_platform
            .as_ref()
            .context("missing build platform")?;
        definition["internalParameters"] = json!({
            "buildPlatform": host.to_string(),
            "layerDiffIDs": image.config["rootfs"]["diff_ids"]
        });
    }
    Ok(json!({
        "buildDefinition": definition,
        "runDetails": {
            "builder": {"id": "urn:flashbake:native", "version": {"flashbake": VERSION}}
        }
    }))
}

fn packages(root: &Path) -> Result<BTreeSet<(String, String)>> {
    let mut packages = BTreeSet::new();
    for (path, name, version) in [
        ("lib/apk/db/installed", "P:", "V:"),
        ("var/lib/dpkg/status", "Package: ", "Version: "),
    ] {
        let path = rootfs::resolve(root, Path::new(path))?;
        if !path.is_file() {
            continue;
        }
        let data = fs::read_to_string(path)?;
        for entry in data.split("\n\n") {
            if entry
                .lines()
                .any(|s| s.starts_with("Status: ") && !s.ends_with(" installed"))
            {
                continue;
            }
            let find = |prefix: &str| entry.lines().find_map(|s| s.strip_prefix(prefix));
            if let (Some(n), Some(v)) = (find(name), find(version)) {
                packages.insert((n.to_owned(), v.to_owned()));
            }
        }
    }
    Ok(packages)
}

fn spdx(store: &Store, image: &Image, digest: &str, epoch: Option<u64>) -> Result<Value> {
    let root = rootfs::flattened(store, image)?;
    let created = encoding::timestamp(match epoch {
        Some(n) => n,
        None => SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
    })?;
    let mut files = vec![];
    let mut relationships = vec![
        json!({"spdxElementId":"SPDXRef-DOCUMENT","relationshipType":"DESCRIBES","relatedSpdxElement":"SPDXRef-Image"}),
    ];
    let mut hashes = vec![];
    let mut buf = vec![0; 128 * 1024];
    let mut link = |id: &str| {
        relationships.push(json!({"spdxElementId":"SPDXRef-Image","relationshipType":"CONTAINS","relatedSpdxElement":id}))
    };
    for entry in WalkDir::new(root.path())
        .follow_links(false)
        .sort_by_file_name()
    {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry
            .path()
            .strip_prefix(root.path())?
            .to_str()
            .context("SPDX requires UTF-8 paths")?;
        let mut f = File::open(entry.path())?;
        // SPDX 2.3 requires SHA-1 for verification codes. Include SHA-256 for
        // all files as well. OCI content addressing always uses SHA-256.
        let mut sha1 = sha1::Sha1::new();
        let mut sha256 = Sha256::new();
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            sha1.update(&buf[..n]);
            sha256.update(&buf[..n]);
        }
        let sha1 = hex::encode(sha1.finalize());
        let id = format!("SPDXRef-File-{}", files.len());
        link(&id);
        files.push(json!({"SPDXID":id,"fileName":format!("./{name}"),
            "checksums":[{"algorithm":"SHA1","checksumValue":sha1},{"algorithm":"SHA256","checksumValue":hex::encode(sha256.finalize())}],
            "licenseConcluded":"NOASSERTION","copyrightText":"NOASSERTION"}));
        hashes.push(sha1);
    }
    hashes.sort_unstable();
    let verification = hex::encode(sha1::Sha1::digest(hashes.concat()));
    let name = format!("image-{}", hex_digest(digest)?);
    let mut pkgs = vec![
        json!({"SPDXID":"SPDXRef-Image","name":name,"downloadLocation":"NOASSERTION",
        "filesAnalyzed":true,"packageVerificationCode":{"packageVerificationCodeValue":verification},
        "licenseConcluded":"NOASSERTION","licenseDeclared":"NOASSERTION","copyrightText":"NOASSERTION",
        "primaryPackagePurpose":"CONTAINER"}),
    ];
    for (n, v) in packages(root.path())? {
        let id = format!("SPDXRef-Package-{}", pkgs.len());
        link(&id);
        pkgs.push(json!({"SPDXID":id,"name":n,"versionInfo":v,"downloadLocation":"NOASSERTION","filesAnalyzed":false,
            "licenseConcluded":"NOASSERTION","licenseDeclared":"NOASSERTION","copyrightText":"NOASSERTION"}));
    }
    Ok(
        json!({"spdxVersion":"SPDX-2.3","SPDXID":"SPDXRef-DOCUMENT","dataLicense":"CC0-1.0","name":name,
        "documentNamespace":format!("urn:flashbake:spdx:{}",store::hash(format!("{name}/{created}/{VERSION}"))),
        "creationInfo":{"created":created,"creators":[format!("Tool: flashbake-{VERSION}")]},
        "packages":pkgs,"files":files,"relationships":relationships}),
    )
}

pub fn bundle(
    store: &Store,
    opts: &Build,
    options: &Options,
    image: &Image,
    member: &Committed,
) -> Result<Bundle> {
    let subject = &member.manifest.digest;
    let mut layers = vec![];
    let mut add = |kind: &str, predicate: Value| -> Result<()> {
        let body = json!({
            "_type": "https://in-toto.io/Statement/v1",
            "predicateType": kind,
            "predicate": predicate,
            "subject": [{
                "name": format!("urn:oci:manifest:{subject}"),
                "digest": {"sha256": hex_digest(subject)?}
            }]
        });
        let mut d = store.put(STATEMENT, &serde_json::to_vec(&body)?)?;
        d.extra.insert(
            "annotations".into(),
            json!({"in-toto.io/predicate-type":kind}),
        );
        layers.push(d);
        Ok(())
    };
    if let Some(max) = options.provenance {
        add(SLSA, provenance(opts, image, max)?)?;
    }
    if options.sbom {
        add(SPDX, spdx(store, image, subject, encoding::epoch(opts)?)?)?;
    }
    let config = store.put(
        store::CONFIG,
        &serde_json::to_vec(&json!({
            "architecture": "unknown",
            "os": "unknown",
            "config": {},
            "rootfs": {
                "type": "layers",
                "diff_ids": layers.iter().map(|d| &d.digest).collect::<Vec<_>>()
            }
        }))?,
    )?;
    let mut manifest = store.put(
        store::MANIFEST,
        &serde_json::to_vec(&json!({
            "schemaVersion":2,"mediaType":store::MANIFEST,"config":config,"layers":layers
        }))?,
    )?;
    manifest.extra.insert(
        "platform".into(),
        json!({"os":"unknown","architecture":"unknown"}),
    );
    manifest.extra.insert(
        "annotations".into(),
        json!({
            "vnd.docker.reference.type": "attestation-manifest",
            "vnd.docker.reference.digest": subject
        }),
    );
    Ok(Bundle::single(Committed {
        config,
        manifest,
        layers,
    }))
}

pub fn sidecars(bundle: &Bundle, index: usize) -> Result<Vec<(&'static str, &Descriptor)>> {
    let member = bundle
        .images()
        .nth(index)
        .context("missing image for filesystem export")?;
    let mut files = vec![];
    for m in &bundle.manifests {
        if !m.manifest.is_attestation()
            || annotation(&m.manifest, "vnd.docker.reference.digest")
                != Some(member.manifest.digest.as_str())
        {
            continue;
        }
        for layer in &m.layers {
            let name = match annotation(layer, "in-toto.io/predicate-type") {
                Some(SPDX) => "sbom.spdx.json",
                Some(SLSA) => "provenance.json",
                _ => continue,
            };
            files.push((name, layer));
        }
    }
    Ok(files)
}

fn annotation<'a>(desc: &'a Descriptor, key: &str) -> Option<&'a str> {
    desc.extra.get("annotations")?.get(key)?.as_str()
}

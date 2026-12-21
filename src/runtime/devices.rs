//! Resolve authorized selectors on the execution host. Only installed CDI
//! specs can provide edits to the OCI process and mount configuration.
use crate::resources::Device;
use anyhow::{Context, Result, ensure};
use container_device_interface::{
    cache::{new_cache, with_auto_refresh},
    spec_dirs::with_spec_dirs,
};
use serde_json::{Value, json};
use std::{collections::BTreeSet, env, os::unix::fs::FileTypeExt, path::Path};

#[cfg(test)]
mod inject_tests;

pub fn inject(config: &mut Value, requests: &[Device]) -> Result<()> {
    for device in requests.iter().filter(|d| d.name.starts_with('/')) {
        let path = Path::new(&device.name);
        if !path.try_exists()? {
            ensure!(!device.required, "missing required device {}", device.name);
            continue;
        }
        let kind = path.symlink_metadata()?.file_type();
        ensure!(
            kind.is_block_device() || kind.is_char_device(),
            "expected a device node"
        );
        config["mounts"]
            .as_array_mut()
            .context("missing OCI mounts")?
            .push(json!({
                "destination":path,"type":"bind","source":path,"options":["bind","nosuid","noexec"]
            }));
    }
    let named: Vec<_> = requests
        .iter()
        .filter(|r| !r.name.starts_with('/'))
        .collect();
    if named.is_empty() {
        return Ok(());
    }
    let mut options = vec![with_auto_refresh(false)];
    if let Ok(dirs) = env::var("FLASHBAKE_CDI_DIR") {
        let dirs: Vec<_> = dirs.split(':').collect();
        ensure!(
            dirs.iter().all(|d| Path::new(d).is_absolute()),
            "CDI paths must be absolute"
        );
        options.push(with_spec_dirs(&dirs));
    }
    let cdi = new_cache(options);
    let mut cache = cdi
        .lock()
        .map_err(|_| anyhow::anyhow!("could not open CDI devices"))?;
    let mut available = cache.list_devices();
    available.sort_unstable();
    let mut selected = BTreeSet::new();
    for request in named {
        let mut found = false;
        for id in &available {
            let Some((kind, _)) = id.split_once('=') else {
                continue;
            };
            let class = if request.name.contains('/') {
                false
            } else {
                let device = cache.get_device(id).context("missing CDI entry")?;
                let data = serde_json::to_value(&device.cdi_device)?;
                data["annotations"]["org.mobyproject.buildkit.device.class"] == request.name
            };
            let first = kind == request.name;
            if first
                || id == &request.name
                || request.name.strip_suffix("=*") == Some(kind)
                || class
            {
                selected.insert(id.clone());
                found = true;
                if first {
                    break;
                }
            }
        }
        ensure!(
            found || !request.required,
            "required CDI device {} was not found",
            request.name
        );
    }
    if !selected.is_empty() {
        let mut spec: oci_spec::runtime::Spec = serde_json::from_value(config.clone())?;
        cache
            .inject_devices(Some(&mut spec), selected.into_iter().collect())
            .map_err(|e| anyhow::anyhow!("CDI device configuration failed: {e}"))?;
        *config = serde_json::to_value(spec)?;
    }
    Ok(())
}

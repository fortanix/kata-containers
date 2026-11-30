// Copyright (c) 2025 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use std::{io::ErrorKind, path::Path};

use anyhow::{Context, Result};
use hypervisor::{utils::uses_native_ccw_bus, BlockConfigModern, BlockDeviceAio};
use kata_types::{
    config::hypervisor::{
        Hypervisor as HypervisorConfig, VIRTIO_BLK_CCW, VIRTIO_BLK_PCI, VIRTIO_SCSI,
    },
    prefix_with_rootless_dir,
    unmeasured_initdata::{parse_unmeasured_initdata, unmeasured_initdata_enabled},
};

use super::initdata_block;

/// The path /run/kata-containers/shared/initdata, combined with the sandbox ID,
/// will form the default directory for storing the initdata image.
pub const DEFAULT_KATA_SHARED_INIT_DATA_PATH: &str = "/run/kata-containers/shared/initdata";

/// kata initdata image
pub const KATA_INIT_DATA_IMAGE: &str = "initdata.image";

/// Unmeasured data shares the sandbox's initdata directory, but has its own image.
pub const KATA_UNMEASURED_INIT_DATA_IMAGE: &str = "unmeasured-initdata.image";

/// InitDataConfig which is a tuple of Block Device Config and its digest of the encoded
/// string included in the disk. And, both of them will come up at the same time.
#[derive(Clone, Debug)]
pub struct InitDataConfig(pub BlockConfigModern, pub String);

/// The path /run/kata-containers/shared/initdata, combined with the sandbox ID,
/// will form the directory for storing the initdata image.
/// The directory will be prefixed with the rootless directory when running in rootless mode
pub fn kata_shared_init_data_path() -> String {
    prefix_with_rootless_dir(DEFAULT_KATA_SHARED_INIT_DATA_PATH)
}

/// Driver for the unmeasured initdata disk.
///
/// Follow the sandbox's configured block driver when it is virtio-scsi: the disk then sits on the
/// existing scsi0 bus like the measured initdata disk and needs no PCI slot of its own. A
/// virtio-blk-pci disk takes the next free slot, which collides with the fixed GPU root port at slot 9
/// on the nvidia-gpu runtime-rs layouts. Any other configured driver (virtio-pmem, nvdimm, ...) is a
/// container-rootfs driver the guest processor cannot discover, so fall back to virtio-blk.
fn unmeasured_initdata_driver(config: &HypervisorConfig) -> &'static str {
    if uses_native_ccw_bus() {
        VIRTIO_BLK_CCW
    } else if config.blockdev_info.block_device_driver == VIRTIO_SCSI {
        VIRTIO_SCSI
    } else {
        VIRTIO_BLK_PCI
    }
}

/// Prepare a separate, read-only disk without changing the measured initdata digest.
pub fn prepare_unmeasured_initdata(
    config: &HypervisorConfig,
    image_path: &Path,
) -> Result<Option<BlockConfigModern>> {
    let data = &config.security_info.unmeasured_initdata;
    if data.is_empty() || !unmeasured_initdata_enabled(&config.security_info.initdata)? {
        return Ok(None);
    }
    parse_unmeasured_initdata(data).context("validate unmeasured initdata")?;
    initdata_block::push_unmeasured_data(image_path, data)?;
    Ok(Some(BlockConfigModern {
        path_on_host: image_path.display().to_string(),
        serial_override: "unmeasured-initdata".to_string(),
        is_readonly: true,
        // The processor discovers the disk by magic number among /dev/vd* and /dev/sd*.
        // A container-rootfs driver such as virtio-pmem would be undiscoverable.
        driver_option: unmeasured_initdata_driver(config).into(),
        blkdev_aio: BlockDeviceAio::Native,
        num_queues: config.blockdev_info.num_queues,
        queue_size: config.blockdev_info.queue_size,
        ..Default::default()
    }))
}

/// Remove both initialization disks once the sandbox VMM has stopped.
pub fn cleanup_initdata(sid: &str) -> Result<()> {
    let path = Path::new(&kata_shared_init_data_path()).join(sid);
    cleanup_initdata_dir(&path)
}

fn cleanup_initdata_dir(path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => {
            Err(err).with_context(|| format!("remove initdata directory {}", path.display()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unmeasured_cleanup_removes_only_the_sandbox_directory() {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = dir.path().join("sandbox");
        let other = dir.path().join("other");
        std::fs::create_dir(&sandbox).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::fs::write(sandbox.join(KATA_INIT_DATA_IMAGE), "measured").unwrap();
        std::fs::write(sandbox.join(KATA_UNMEASURED_INIT_DATA_IMAGE), "unmeasured").unwrap();
        cleanup_initdata_dir(&sandbox).unwrap();
        assert!(!sandbox.exists());
        assert!(other.exists());
        // Cleanup is idempotent: removing an already absent sandbox directory succeeds.
        cleanup_initdata_dir(&sandbox).unwrap();
    }

    #[test]
    fn unmeasured_disk_requires_measured_opt_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(KATA_UNMEASURED_INIT_DATA_IMAGE);
        let mut config = HypervisorConfig::default();
        config.security_info.unmeasured_initdata = "version = \"0.1.0\"\n[data]\n".into();
        config.blockdev_info.block_device_driver = "virtio-pmem".into();
        assert!(prepare_unmeasured_initdata(&config, &path)
            .unwrap()
            .is_none());
        assert!(!path.exists());
        for enabled in [false, true] {
            let allowed_keys = if enabled { "['aa.toml']" } else { "[]" };
            config.security_info.initdata = format!(
                r#"version = "0.1.0"
algorithm = "sha256"
[data]
"unmeasured-initdata-cfg.toml" = '''
enabled = {enabled}
allowed_keys = {allowed_keys}
'''
"#
            );
            let block = prepare_unmeasured_initdata(&config, &path).unwrap();
            assert_eq!(block.is_some(), enabled);
            assert_eq!(path.exists(), enabled);
            if let Some(block) = block {
                assert!(block.is_readonly);
                assert_eq!(
                    block.driver_option,
                    if uses_native_ccw_bus() {
                        VIRTIO_BLK_CCW
                    } else {
                        VIRTIO_BLK_PCI
                    }
                );
                // virtio-scsi sandboxes attach the disk on the scsi bus, with no PCI slot of its own.
                config.blockdev_info.block_device_driver = VIRTIO_SCSI.into();
                assert_eq!(
                    unmeasured_initdata_driver(&config),
                    if uses_native_ccw_bus() {
                        VIRTIO_BLK_CCW
                    } else {
                        VIRTIO_SCSI
                    }
                );
                config.blockdev_info.block_device_driver = "virtio-pmem".into();
                assert_eq!(block.serial_override, "unmeasured-initdata");
                assert_eq!(&std::fs::read(&path).unwrap()[..8], b"unmsrdat");
                config.security_info.unmeasured_initdata = "invalid".into();
                assert!(prepare_unmeasured_initdata(&config, &path).is_err());
            }
        }
    }
}

use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use super::{volume_io, VolumeError};

const SECTOR_BYTES: u64 = 512;
const START_SECTOR: u32 = 2048;

pub(super) async fn format(raw: &Path, bytes: u64) -> Result<(), VolumeError> {
    let start = u64::from(START_SECTOR) * SECTOR_BYTES;
    let partition_bytes = bytes.checked_sub(start).ok_or(VolumeError::InvalidSize)?;
    let sectors =
        u32::try_from(partition_bytes / SECTOR_BYTES).map_err(|_| VolumeError::InvalidSize)?;
    let partition = raw.with_extension("ntfs");
    let file = File::create(&partition).await.map_err(volume_io)?;
    file.set_len(partition_bytes).await.map_err(volume_io)?;
    drop(file);
    let output = Command::new("mkntfs")
        .args([
            "-F", "-Q", "-s", "512", "-p", "2048", "-H", "255", "-S", "63",
        ])
        .arg(&partition)
        .output()
        .await
        .map_err(|error| VolumeError::Storage(format!("run mkntfs: {error}")))?;
    if !output.status.success() {
        return Err(VolumeError::Storage(format!(
            "mkntfs failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }

    let mut mbr = [0; SECTOR_BYTES as usize];
    // A different disk signature lets Windows bring independently created volumes online.
    mbr[440..444].copy_from_slice(&rand::random::<u32>().to_le_bytes());
    mbr[447..450].copy_from_slice(&[0x20, 0x21, 0x00]);
    mbr[450] = 0x07; // NTFS/basic data
    mbr[451..454].copy_from_slice(&[0xfe, 0xff, 0xff]);
    mbr[454..458].copy_from_slice(&START_SECTOR.to_le_bytes());
    mbr[458..462].copy_from_slice(&sectors.to_le_bytes());
    mbr[510..512].copy_from_slice(&[0x55, 0xaa]);
    let mut disk = File::create(raw).await.map_err(volume_io)?;
    disk.set_len(bytes).await.map_err(volume_io)?;
    disk.write_all(&mbr).await.map_err(volume_io)?;
    drop(disk);
    // Copy only the populated extents of the quick-formatted partition, preserving
    // holes in the raw disk for OverlayBD packaging.
    tokio::task::spawn_blocking({
        let partition = partition.clone();
        let raw = raw.to_owned();
        move || copy_partition(&partition, &raw, start)
    })
    .await
    .map_err(|error| VolumeError::Storage(error.to_string()))?
    .map_err(volume_io)?;
    tokio::fs::remove_file(partition).await.map_err(volume_io)?;
    Ok(())
}

fn copy_partition(partition: &Path, raw: &Path, start: u64) -> io::Result<()> {
    use nix::errno::Errno;
    use nix::unistd::{lseek, Whence};

    let mut source = std::fs::File::open(partition)?;
    let mut disk = std::fs::OpenOptions::new().write(true).open(raw)?;
    let mut offset = 0;
    loop {
        let data = match lseek(&source, offset, Whence::SeekData) {
            Ok(data) => data,
            Err(Errno::ENXIO) => break,
            Err(Errno::EINVAL) => {
                source.seek(SeekFrom::Start(0))?;
                disk.seek(SeekFrom::Start(start))?;
                io::copy(&mut source, &mut disk)?;
                break;
            }
            Err(error) => return Err(error.into()),
        };
        let hole = lseek(&source, data, Whence::SeekHole)?;
        source.seek(SeekFrom::Start(data as u64))?;
        disk.seek(SeekFrom::Start(start + data as u64))?;
        io::copy(&mut (&mut source).take((hole - data) as u64), &mut disk)?;
        offset = hole;
    }
    disk.sync_all()
}

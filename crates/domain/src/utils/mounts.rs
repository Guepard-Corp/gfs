use std::path::{Path, PathBuf};

fn unescape(field: &str) -> PathBuf {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let octal = (bytes[i] == b'\\')
            .then(|| field.get(i + 1..i + 4))
            .flatten()
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        match octal {
            Some(byte) => {
                out.push(byte);
                i += 4;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(out))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(&out).into_owned())
    }
}

fn mounted_at_or_below(mountinfo: &str, dir: &Path) -> Vec<PathBuf> {
    mountinfo
        .lines()
        .filter_map(|line| line.split(' ').nth(4))
        .map(unescape)
        .filter(|mountpoint| mountpoint.starts_with(dir))
        .collect()
}

pub fn mounts_at_or_below(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    if !cfg!(target_os = "linux") {
        return Ok(Vec::new());
    }
    let dir = std::fs::canonicalize(dir)?;
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo")?;
    Ok(mounted_at_or_below(&mountinfo, &dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOUNTINFO: &str = "\
24 1 0:22 / /r rw shared:1 - zfs pool/r rw
25 24 0:23 / /r/.gfs/workspaces/main/0/data rw shared:2 - zfs pool/r/gfsws-1-1 rw
26 24 0:24 / /r/.gfs/workspaces/with\\040space/0/data rw shared:3 - zfs pool/r/gfsws-1-2 rw
27 1 0:25 / /r/.gfs-other/data rw shared:4 - zfs pool/other rw
";

    #[test]
    fn mounts_below_a_directory_exclude_its_siblings_and_decode_escaped_names() {
        assert_eq!(
            mounted_at_or_below(MOUNTINFO, Path::new("/r/.gfs")),
            [
                PathBuf::from("/r/.gfs/workspaces/main/0/data"),
                PathBuf::from("/r/.gfs/workspaces/with space/0/data"),
            ]
        );
    }

    #[test]
    fn the_directory_itself_counts_when_it_is_a_mount_point() {
        assert_eq!(
            mounted_at_or_below(MOUNTINFO, Path::new("/r/.gfs/workspaces/main/0/data")).len(),
            1
        );
    }
}

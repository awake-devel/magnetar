//! File lists as `torrent_files` holds them: the paths joined by newline, the sizes beside them.

use std::fmt::Write as _;

use magnetar_core::model::TorrentFile;

/// `torrent_files.paths` and `.sizes`. Every file keeps its place, because header probes address
/// files by position: a newline in a name becomes a space, an empty name `_`. NUL, which Postgres
/// text cannot hold, is removed. The caller cuts the list to 5000 files, and writes no row for an
/// empty list (`("", [])`, which the table refuses).
pub fn encode(files: &[TorrentFile]) -> (String, Vec<Option<i64>>) {
    let mut paths = String::with_capacity(files.iter().map(|f| f.path.len() + 1).sum());
    let mut sizes = Vec::with_capacity(files.len());
    for (i, f) in files.iter().enumerate() {
        if i > 0 {
            paths.push('\n');
        }
        let start = paths.len();
        paths.extend(f.path.chars().filter(|c| *c != '\0').map(|c| match c {
            '\n' => ' ',
            c => c,
        }));
        if paths.len() == start {
            paths.push('_');
        }
        sizes.push(f.size.map(|s| i64::try_from(s).unwrap_or(i64::MAX)));
    }
    (paths, sizes)
}

/// The files of one row, in order.
pub fn decode(paths: &str, sizes: &[Option<i64>]) -> Vec<TorrentFile> {
    if sizes.is_empty() {
        return Vec::new();
    }
    paths
        .split('\n')
        .zip(sizes)
        .map(|(path, size)| TorrentFile {
            path: path.to_string(),
            size: size.and_then(|s| u64::try_from(s).ok()),
        })
        .collect()
}

/// Sizes as the text of a `bigint[]`, for a statement that takes the lists of many torrents:
/// Postgres has no array of arrays of different lengths, so it is a `text[]` of these.
pub fn sizes_literal(sizes: &[Option<i64>]) -> String {
    let mut out = String::with_capacity(2 + sizes.len() * 11);
    out.push('{');
    for (i, s) in sizes.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match s {
            Some(s) => write!(out, "{s}").expect("write to a String"),
            None => out.push_str("NULL"),
        }
    }
    out.push('}');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(path: &str, size: Option<u64>) -> TorrentFile {
        TorrentFile {
            path: path.into(),
            size,
        }
    }

    #[test]
    fn round_trip() {
        let files = [
            f("Dir/a.mkv", Some(7)),
            f("é \t\\ {x},\"y\"\r", None),
            f("z", Some(0)),
        ];
        let (paths, sizes) = encode(&files);
        assert_eq!(sizes, [Some(7), None, Some(0)]);
        assert_eq!(decode(&paths, &sizes), files);
        assert_eq!(sizes_literal(&sizes), "{7,NULL,0}");
    }

    /// 3.6 % of the Nostr file lists contain a newline.
    #[test]
    fn no_file_is_dropped_or_split() {
        let files = [
            f("a\nb\n", Some(1)),
            f("", Some(2)),
            f("\0", Some(3)),
            f("\n", Some(4)),
            f("c\0d", Some(u64::MAX)),
        ];
        let (paths, sizes) = encode(&files);
        assert_eq!(paths, "a b \n_\n_\n \ncd");
        assert_eq!(paths.split('\n').count(), files.len());
        assert_eq!(sizes[4], Some(i64::MAX));
        assert_eq!(decode(&paths, &sizes).len(), files.len());
    }

    #[test]
    fn empty_list() {
        assert_eq!(encode(&[]), (String::new(), Vec::new()));
        assert!(decode("", &[]).is_empty());
        assert_eq!(sizes_literal(&[]), "{}");
        // One file without a name is not an empty list.
        assert_eq!(encode(&[f("", None)]), ("_".into(), vec![None]));
    }
}

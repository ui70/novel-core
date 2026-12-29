use super::*;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccc";

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("novel-pool-files-{}", rand::random::<u64>()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn config(&self, key: &str) -> PathBuf {
        let path = self.0.join("instances").join(key).join("config");
        fs::create_dir_all(&path).unwrap();
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn inventory_uses_metadata_only_and_does_not_create_anything() {
    let root = Fixture::new();
    let instances = root.0.join("instances");
    assert!(scan(&root.0.join("missing")).unwrap().rows.is_empty());
    assert!(scan(&root.0).unwrap().rows.is_empty());
    assert!(inspect(&root.0, A).is_err());
    assert!(!instances.exists());
    fs::write(root.config(A).join(FILE_NAME), [0xff, 0xfe]).unwrap();
    fs::write(root.config(B).join(FILE_NAME), []).unwrap();
    assert!(inspect(&root.0, C).is_err());
    fs::create_dir(instances.join(C)).unwrap();
    assert_eq!(inspect(&root.0, C).unwrap().status, "missing");
    fs::create_dir(instances.join("E".repeat(32))).unwrap();
    fs::write(instances.join("d".repeat(32)), b"").unwrap();
    let mut result = scan(&root.0).unwrap();
    assert!(!result.partial);
    assert_eq!(result.invalid, 2);
    result.rows.sort_by(|a, b| a.key.cmp(&b.key));
    assert_eq!(result.rows.len(), 3);
    let regular = &result.rows[0];
    assert_eq!((regular.status, regular.bytes), ("regular", 2));
    assert!(regular.modified > 0 && regular.stamp.is_some());
    assert_eq!(regular.stamp, inspect(&root.0, A).unwrap().stamp);
    assert_eq!(result.rows[1].status, "abnormal");
    assert!(result.rows[1].stamp.is_none());
    assert_eq!(result.rows[2].status, "missing");
    assert!(!instances.join(C).join("config").exists());
    assert!(inspect(&root.0, "../other").is_err());
}

#[test]
fn only_the_exact_previewed_file_can_be_removed() {
    let root = Fixture::new();
    let config = root.config(A);
    let file = config.join(FILE_NAME);
    let other = root.config(B).join(FILE_NAME);
    let filter = config.join("filter.json");
    let backup = config.join("device_pool.json.bak");
    let media = config.parent().unwrap().join("src").join("sample.mp4");
    fs::create_dir(media.parent().unwrap()).unwrap();
    let retained = [&other, &filter, &backup, &media];
    for path in retained {
        fs::write(path, b"keep").unwrap();
    }
    fs::write(&file, b"pool").unwrap();
    let first = inspect(&root.0, A).unwrap().stamp.unwrap();
    assert!(remove_matching(&root.0, B, &first).is_err());
    assert!(remove_matching(&root.0, "../other", &first).is_err());
    fs::write(&file, b"changed").unwrap();
    assert!(remove_matching(&root.0, A, &first).is_err());
    assert_eq!(fs::read(&file).unwrap(), b"changed");
    let current = inspect(&root.0, A).unwrap().stamp.unwrap();
    assert_eq!(remove_matching(&root.0, A, &current).unwrap(), 7);
    assert!(remove_matching(&root.0, A, &current).is_err());
    assert!(!file.exists());
    for path in retained {
        assert_eq!(fs::read(path).unwrap(), b"keep");
    }
}

#[cfg(unix)]
#[test]
fn replaced_file_with_same_size_and_mtime_is_preserved() {
    let root = Fixture::new();
    let file = root.config(A).join(FILE_NAME);
    fs::write(&file, b"pool").unwrap();
    let original = inspect(&root.0, A).unwrap().stamp.unwrap();
    fs::rename(&file, file.with_extension("old")).unwrap();
    fs::write(&file, b"next").unwrap();
    fs::File::open(&file)
        .unwrap()
        .set_modified(original.modified)
        .unwrap();
    assert!(remove_matching(&root.0, A, &original).is_err());
    assert_eq!(fs::read(&file).unwrap(), b"next");
}

#[cfg(unix)]
#[test]
fn links_are_never_cleanup_candidates() {
    use std::os::unix::fs::symlink;
    let root = Fixture::new();
    let config = root.config(A);
    let file = config.join(FILE_NAME);
    fs::write(&file, b"keep").unwrap();
    let preview = inspect(&root.0, A).unwrap().stamp.unwrap();
    let outside = root.0.join("outside");
    fs::hard_link(&file, &outside).unwrap();
    let linked = inspect(&root.0, A).unwrap();
    assert_eq!((linked.status, linked.bytes), ("abnormal", 4));
    assert!(linked.stamp.is_none());
    assert!(remove_matching(&root.0, A, &preview).is_err());
    fs::remove_file(&file).unwrap();
    symlink(&outside, &file).unwrap();
    assert_eq!(inspect(&root.0, A).unwrap().status, "abnormal");
    assert!(remove_matching(&root.0, A, &preview).is_err());
    fs::remove_file(&file).unwrap();
    fs::rename(&outside, &file).unwrap();
    let original = root.0.join("original");
    fs::rename(&config, &original).unwrap();
    symlink(&original, &config).unwrap();
    symlink(config.parent().unwrap(), root.0.join("instances").join(B)).unwrap();
    let result = scan(&root.0).unwrap();
    assert_eq!(result.invalid, 1);
    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].status, "abnormal");
    assert!(inspect(&root.0, B).is_err());
    assert!(remove_matching(&root.0, A, &preview).is_err());
    assert_eq!(fs::read(original.join(FILE_NAME)).unwrap(), b"keep");
    let alias = root.0.join("alias");
    symlink(&root.0, &alias).unwrap();
    assert!(scan(&alias).is_err());
    assert!(inspect(&alias, A).is_err());
}

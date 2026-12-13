//! 드라이브 전체를 훑어 파일·폴더 목록을 만든다.
//!
//! 여러 스레드로 병렬 순회하되 프로세스 우선순위를 낮춰 두므로,
//! 스캔 중에도 사용자가 하던 작업이 느려지지 않는다.

use anyhow::{Context, Result};
use jwalk::WalkDir;
use std::time::UNIX_EPOCH;

use crate::db::Entry;
use crate::volume::Volume;

/// 인덱싱에서 제외할 폴더 이름.
///
/// 사용자 자료가 아니고, 일부는 접근 권한도 없어 오류만 낸다.
/// 하드를 Mac에서도 쓰면 macOS가 만든 폴더가 함께 들어오므로 그것도 뺀다.
const EXCLUDED_DIRS: &[&str] = &[
    // Windows
    "System Volume Information",
    "$RECYCLE.BIN",
    "$Recycle.Bin",
    "Config.Msi",
    "$WinREAgent",
    "Recovery",
    "found.000",
    // macOS
    ".Spotlight-V100",
    ".Trashes",
    ".fseventsd",
    ".TemporaryItems",
    ".DocumentRevisions-V100",
    ".apdisk",
];

fn is_excluded(name: &str) -> bool {
    EXCLUDED_DIRS.iter().any(|e| e.eq_ignore_ascii_case(name))
}

/// 한 번의 스캔 결과.
#[derive(Debug)]
pub struct ScanResult {
    pub entries: Vec<Entry>,
    /// 권한 문제 등으로 읽지 못한 항목 수. 스캔 자체는 계속 진행된다.
    pub errors: usize,
}

/// 볼륨 전체를 훑어 모든 파일과 폴더를 수집한다.
///
/// 경로는 드라이브 루트 기준 상대 경로로 저장한다. 드라이브 문자는
/// 연결할 때마다 바뀌므로 인덱스에 넣으면 안 된다.
pub fn scan_volume(vol: &Volume) -> Result<ScanResult> {
    scan_root(&vol.root_path())
}

/// 지정한 경로 아래를 모두 훑는다. 테스트에서는 임시 폴더를 넘긴다.
pub fn scan_root(root: &str) -> Result<ScanResult> {
    let root_path = std::path::Path::new(root).to_path_buf();

    // 루트를 못 읽으면 순회는 빈 결과를 정상인 것처럼 돌려준다. 그 결과를 인덱스에
    // 반영하면 멀쩡한 항목이 전부 "삭제됨"으로 처리된다. 여기서 실패로 끊는다.
    std::fs::read_dir(&root_path).with_context(|| {
        format!("Could not read {root}. The drive may have been disconnected.")
    })?;

    let mut entries = Vec::new();
    let mut errors = 0usize;

    let walker = WalkDir::new(&root_path)
        .skip_hidden(false)
        .follow_links(false) // 심볼릭 링크를 따라가면 순환에 빠질 수 있다
        .sort(false)
        .process_read_dir(|_depth, _path, _state, children| {
            children.retain(|child| match child {
                Ok(e) => !(e.file_type.is_dir() && is_excluded(&e.file_name.to_string_lossy())),
                Err(_) => true, // 오류는 여기서 거르지 않고 아래에서 센다
            });
        });

    for result in walker {
        let entry = match result {
            Ok(e) => e,
            Err(_) => {
                errors += 1;
                continue;
            }
        };

        // 폴더 목록을 읽지 못해도 jwalk는 그 폴더를 정상 항목으로 내보내고 오류는
        // 여기에만 남긴다. 세지 않으면 하위 트리가 빠진 결과가 "오류 없음"으로 통과한다.
        if entry.read_children.as_ref().is_some_and(|c| c.error().is_some()) {
            errors += 1;
        }

        // 첫 항목은 루트 자기 자신이므로 인덱스에 넣지 않는다.
        if entry.depth() == 0 {
            continue;
        }

        let full = entry.path();
        let Ok(rel) = full.strip_prefix(&root_path) else {
            continue;
        };
        let rel = rel.to_string_lossy().to_string();
        if rel.is_empty() {
            continue;
        }

        let is_dir = entry.file_type().is_dir();
        let (size, mtime) = match entry.metadata() {
            Ok(m) => {
                let mtime = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                (if is_dir { 0 } else { m.len() }, mtime)
            }
            Err(_) => {
                errors += 1;
                (0, 0)
            }
        };

        entries.push(Entry {
            name: entry.file_name().to_string_lossy().to_string(),
            path: rel,
            is_dir,
            size,
            mtime,
        });
    }

    Ok(ScanResult { entries, errors })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn 파일과_폴더를_모두_수집한다() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("작업")).unwrap();
        fs::write(tmp.path().join("작업\\메모.txt"), b"hello").unwrap();
        fs::write(tmp.path().join("루트.txt"), b"hi").unwrap();

        let r = scan_root(&tmp.path().to_string_lossy()).unwrap();
        let mut paths: Vec<_> = r.entries.iter().map(|e| e.path.clone()).collect();
        paths.sort();

        assert_eq!(paths, vec!["루트.txt", "작업", "작업\\메모.txt"]);
        assert_eq!(r.errors, 0);
    }

    #[test]
    fn 경로는_루트_기준_상대경로다() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("a\\b")).unwrap();
        fs::write(tmp.path().join("a\\b\\c.txt"), b"x").unwrap();

        let r = scan_root(&tmp.path().to_string_lossy()).unwrap();
        let c = r.entries.iter().find(|e| e.name == "c.txt").unwrap();

        assert_eq!(c.path, "a\\b\\c.txt");
        // 드라이브 문자나 임시 폴더 경로가 새어 들어가면 안 된다.
        assert!(!c.path.contains(':'));
    }

    #[test]
    fn 파일_크기와_폴더_구분이_기록된다() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("폴더")).unwrap();
        fs::write(tmp.path().join("파일.bin"), vec![0u8; 1234]).unwrap();

        let r = scan_root(&tmp.path().to_string_lossy()).unwrap();
        let dir = r.entries.iter().find(|e| e.name == "폴더").unwrap();
        let f = r.entries.iter().find(|e| e.name == "파일.bin").unwrap();

        assert!(dir.is_dir);
        assert_eq!(dir.size, 0);
        assert!(!f.is_dir);
        assert_eq!(f.size, 1234);
        assert!(f.mtime > 0);
    }

    #[test]
    fn 시스템_폴더는_건너뛴다() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("System Volume Information")).unwrap();
        fs::write(tmp.path().join("System Volume Information\\숨김.dat"), b"x").unwrap();
        fs::write(tmp.path().join("내자료.txt"), b"x").unwrap();

        let r = scan_root(&tmp.path().to_string_lossy()).unwrap();
        let names: Vec<_> = r.entries.iter().map(|e| e.name.as_str()).collect();

        assert!(names.contains(&"내자료.txt"));
        assert!(!names.contains(&"System Volume Information"));
        assert!(!names.contains(&"숨김.dat"));
    }

    #[test]
    fn 루트_자신은_포함되지_않는다() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("a.txt"), b"x").unwrap();

        let r = scan_root(&tmp.path().to_string_lossy()).unwrap();
        assert_eq!(r.entries.len(), 1);
    }

    #[test]
    fn 빈_폴더도_결과가_비어_있을_뿐_실패하지_않는다() {
        let tmp = tempfile::tempdir().unwrap();
        let r = scan_root(&tmp.path().to_string_lossy()).unwrap();
        assert!(r.entries.is_empty());
    }

    #[test]
    fn 제외_판정은_대소문자를_가리지_않는다() {
        assert!(is_excluded("$RECYCLE.BIN"));
        assert!(is_excluded("$Recycle.Bin"));
        assert!(is_excluded("system volume information"));
        assert!(!is_excluded("내 프로젝트"));
    }

    #[test]
    fn 맥이_만든_폴더도_제외한다() {
        // Mac에서도 쓰는 하드에는 이런 폴더가 딸려 온다.
        assert!(is_excluded(".Spotlight-V100"));
        assert!(is_excluded(".Trashes"));
        assert!(is_excluded(".fseventsd"));
        // 사용자가 만든 점 폴더는 지켜야 한다.
        assert!(!is_excluded(".git"));
        assert!(!is_excluded(".작업폴더"));
    }

    /// 하드가 분리되면 순회는 빈 결과를 정상처럼 돌려준다.
    /// 그대로 반영하면 인덱스가 통째로 지워지므로, 스캔 단계에서 막아야 한다.
    #[test]
    fn 읽을_수_없는_루트는_빈_결과가_아니라_실패다() {
        let err = scan_root("Z:\\없는드라이브").unwrap_err();
        assert!(format!("{err:#}").contains("Could not read"));
    }

    #[test]
    fn 스캔_직전에_사라진_폴더도_실패로_처리한다() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_string_lossy().to_string();
        drop(tmp);

        assert!(scan_root(&path).is_err());
    }

    /// 폴더 목록을 읽지 못하면 jwalk는 그 폴더를 오류가 아닌 정상 항목으로 내보내고
    /// 오류는 `read_children`에만 남긴다. 그것을 세지 않으면 하위 항목이 통째로 빠진
    /// 결과가 "오류 없음"으로 통과해, 인덱스에서 그 하위 트리가 지워진다.
    #[test]
    fn 목록을_읽지_못한_폴더는_오류로_센다() {
        let tmp = tempfile::tempdir().unwrap();
        let locked = tmp.path().join("잠김");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("안.txt"), b"x").unwrap();
        let _guard = DenyList::new(&locked);
        // 관리자 토큰으로 돌면 거부가 먹히지 않는다(2026-12-13 관찰). 그때는 시험이 성립하지 않는다.
        if std::fs::read_dir(&locked).is_ok() {
            eprintln!("목록 읽기 거부가 걸리지 않는 환경이라 건너뜀(관리자 토큰 등)");
            return;
        }

        let r = scan_root(&tmp.path().to_string_lossy()).unwrap();

        assert_eq!(r.errors, 1);
    }

    /// 폴더의 목록 읽기를 막고, 테스트가 실패해도 끝날 때 되돌린다.
    struct DenyList(std::path::PathBuf);

    impl DenyList {
        fn new(dir: &std::path::Path) -> Self {
            let user = std::env::var("USERNAME").unwrap();
            let ok = std::process::Command::new("icacls")
                .arg(dir)
                .args(["/deny", &format!("{user}:(RD)")])
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "icacls로 권한을 막지 못했다");
            DenyList(dir.to_path_buf())
        }
    }

    impl Drop for DenyList {
        fn drop(&mut self) {
            let user = std::env::var("USERNAME").unwrap();
            let _ = std::process::Command::new("icacls")
                .arg(&self.0)
                .args(["/remove:d", &user])
                .output();
        }
    }

    /// 사용자는 스캔이 도는 줄 모르고 탐색기에서 파일을 옮기거나 지운다.
    /// 순회 도중 사라진 항목이 있어도 스캔 전체가 실패하면 안 된다.
    #[test]
    fn 스캔_도중_파일이_사라져도_끝까지_진행한다() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        for i in 0..3000 {
            fs::write(root.join(format!("f{i}.txt")), b"x").unwrap();
        }

        let victim = root.clone();
        let mover = std::thread::spawn(move || {
            // 탐색기에서 잘라내기·삭제·이름 변경을 하는 상황을 흉내 낸다.
            for i in 0..3000 {
                let _ = fs::remove_file(victim.join(format!("f{i}.txt")));
                let _ = fs::rename(
                    victim.join(format!("f{}.txt", i + 1)),
                    victim.join(format!("r{i}.txt")),
                );
            }
        });

        let result = scan_root(&root.to_string_lossy()).unwrap();
        mover.join().unwrap();

        // 몇 개가 잡혔는지는 타이밍에 달렸다. 중요한 건 패닉 없이 끝났다는 것이다.
        assert!(result.entries.len() <= 6000);
    }

    /// 스캔은 메타데이터만 읽는다. 파일 핸들을 붙들고 있으면
    /// 사용자가 그 파일을 지우거나 옮기지 못하게 막게 된다.
    #[test]
    fn 스캔은_파일을_잠그지_않는다() {
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..500 {
            fs::write(tmp.path().join(format!("f{i}.txt")), b"x").unwrap();
        }

        scan_root(&tmp.path().to_string_lossy()).unwrap();

        for i in 0..500 {
            fs::remove_file(tmp.path().join(format!("f{i}.txt")))
                .unwrap_or_else(|e| panic!("f{i}.txt를 지울 수 없다 - 스캔이 잠그고 있다: {e}"));
        }
    }
}

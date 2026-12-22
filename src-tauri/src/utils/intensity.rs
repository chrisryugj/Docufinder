//! 인덱싱 강도(설정 → 시스템 → 성능)를 문서 읽기와 OCR 에 적용한다 (이슈 #56).
//!
//! 종전에는 벡터 인덱싱만 이 설정을 따랐다. "백그라운드" 로 두어도 문서를 읽는 node 네 개가 보통
//! 우선순위로 돌면서 저마다 코어 수만큼 OCR 스레드를 만들어, 수식 OCR 을 켠 PC 는 CPU 를 거의 다 썼다.

use crate::commands::settings::IndexingIntensity;
use std::process::{Child, Command};
use std::sync::RwLock;

static CURRENT: RwLock<IndexingIntensity> = RwLock::new(IndexingIntensity::Balanced);

/// 설정을 불러오거나 저장할 때 부른다. 돌고 있는 인덱싱에는 다음 문서부터 적용된다.
pub fn set(intensity: IndexingIntensity) {
    if let Ok(mut current) = CURRENT.write() {
        *current = intensity;
    }
}

pub fn current() -> IndexingIntensity {
    CURRENT.read().map(|c| c.clone()).unwrap_or_default()
}

impl IndexingIntensity {
    /// 동시에 읽는 문서 수 상한. 백그라운드는 한 개씩 읽는다.
    pub fn max_parsers(&self) -> usize {
        match self {
            Self::Background => 1,
            _ => usize::MAX,
        }
    }

    /// 문서를 읽는 node 한 개가 OCR 계산에 쓸 스레드 수
    pub fn ocr_threads(&self) -> usize {
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
        ocr_threads_for(self, cores)
    }

    /// 제한 시간에 곱할 값. 우선순위가 낮으면 다른 프로그램이 바쁠 때 같은 일에 몇 배가 걸린다.
    pub fn timeout_scale(&self) -> u32 {
        match self {
            Self::Background => 3,
            _ => 1,
        }
    }
}

/// 문서를 네 개까지 함께 읽으므로 한 개 몫만 준다. 수식·글 OCR 은 스레드를 2개보다 늘려도 거의 빨라지지
/// 않고 CPU 시간만 는다.
fn ocr_threads_for(intensity: &IndexingIntensity, cores: usize) -> usize {
    match intensity {
        IndexingIntensity::Fast => (cores / 4).max(2),
        IndexingIntensity::Balanced => (cores / 8).max(1),
        IndexingIntensity::Background => 1,
    }
}

/// kordoc 에 OCR 스레드 수와 쪽 제한 시간을 넘긴다. kordoc 의 수식 쪽 제한은 60초인데, 4코어 PC 에서 문서
/// 네 개를 함께 읽으면 한 쪽에 50초 안팎이 걸려 느린 PC 는 쪽을 놓친다.
/// 둘 다 kordoc 4.26.5 부터 읽고, 그 전 판은 무시한다.
pub fn limit_ocr(cmd: &mut Command, intensity: &IndexingIntensity) {
    let page_secs = 120 * intensity.timeout_scale();
    cmd.env("KORDOC_ORT_THREADS", intensity.ocr_threads().to_string())
        .env("KORDOC_OCR_PAGE_TIMEOUT_SEC", page_secs.to_string());
}

/// 자식 프로세스의 우선순위를 강도에 맞게 낮춘다. 실패해도 인덱싱은 그대로 진행한다.
pub fn lower_child_priority(child: &Child, intensity: &IndexingIntensity) {
    if *intensity != IndexingIntensity::Background {
        return;
    }
    #[cfg(windows)]
    let ok = {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Threading::{SetPriorityClass, IDLE_PRIORITY_CLASS};
        unsafe { SetPriorityClass(child.as_raw_handle() as _, IDLE_PRIORITY_CLASS) != 0 }
    };
    #[cfg(unix)]
    let ok = unsafe { libc::setpriority(libc::PRIO_PROCESS, child.id(), 15) == 0 };
    if !ok {
        tracing::warn!("문서 읽기 프로세스의 우선순위를 낮추지 못했습니다");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ocr_threads_follow_intensity() {
        use IndexingIntensity::{Background, Balanced, Fast};
        for (cores, fast, balanced) in [(2, 2, 1), (4, 2, 1), (8, 2, 1), (16, 4, 2), (24, 6, 3)] {
            assert_eq!(ocr_threads_for(&Fast, cores), fast, "빠르게 {cores}");
            assert_eq!(ocr_threads_for(&Balanced, cores), balanced, "균형 {cores}");
            assert_eq!(ocr_threads_for(&Background, cores), 1, "백그라운드 {cores}");
        }
    }

    #[test]
    fn ocr_limits_reach_the_child_environment() {
        let env = |intensity: IndexingIntensity| {
            let mut cmd = Command::new("node");
            limit_ocr(&mut cmd, &intensity);
            let get = |name: &str| {
                cmd.get_envs()
                    .find(|(k, _)| *k == name)
                    .and_then(|(_, v)| v)
                    .map(|v| v.to_string_lossy().into_owned())
            };
            (
                get("KORDOC_ORT_THREADS"),
                get("KORDOC_OCR_PAGE_TIMEOUT_SEC"),
            )
        };
        assert_eq!(
            env(IndexingIntensity::Background),
            (Some("1".into()), Some("360".into()))
        );
        let (threads, page_limit) = env(IndexingIntensity::Balanced);
        assert!(threads.is_some_and(|t| t.parse::<usize>().unwrap() >= 1));
        assert_eq!(page_limit, Some("120".into()));
    }

    #[cfg(unix)]
    #[test]
    fn only_background_lowers_child_priority() {
        let nice = |intensity: IndexingIntensity| {
            let mut child = Command::new("sleep").arg("5").spawn().unwrap();
            lower_child_priority(&child, &intensity);
            let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, child.id()) };
            let _ = child.kill();
            let _ = child.wait();
            nice
        };
        assert_eq!(nice(IndexingIntensity::Background), 15);
        assert_eq!(
            nice(IndexingIntensity::Balanced),
            nice(IndexingIntensity::Fast)
        );
    }
}

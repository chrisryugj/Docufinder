//! 창 위치 보정 (이슈 #56): 작업 표시줄에 가려진 창을 밖으로 옮긴다.
//!
//! Windows 11 은 작업 표시줄을 위·왼쪽·오른쪽으로 옮길 수 있는데, 이미 그 자리에 있던 창은 옮겨 주지 않는다.
//! window-state 플러그인도 저장된 좌표가 모니터 안인지만 보고 되살려, 제목 줄이 가려진 채로 다시 열린다.
//! 최대화·최소화한 창은 Windows 가 작업 영역에 맞춘다.

/// 화면 사각형: (왼쪽, 위, 오른쪽, 아래), 물리 픽셀
type Rect = (i32, i32, i32, i32);

/// 작업 표시줄이 있는 쪽에 가장자리가 걸친 창의 새 (왼쪽, 위). 옮길 필요가 없으면 None.
///
/// - 위: 제목 줄이 작업 영역보다 위면 잡아서 옮길 수 없으므로 늘 내린다.
/// - 왼쪽·오른쪽: 그 모니터 가장자리에 작업 표시줄이 있고 창이 모니터 안에서 걸친 때만 옮긴다.
///   모니터 밖까지 끌어다 둔 창은 사용자가 정한 자리라 그대로 둔다.
/// - 아래: 제목 줄이 보여 직접 옮길 수 있고, 창 아래쪽을 가려 두고 쓰는 일이 흔해 그대로 둔다.
///
/// `border` 는 창 좌우의 투명 테두리 폭. 화면 끝에 맞춘 창은 그만큼 밖으로 나가 있다.
#[cfg_attr(not(windows), allow(dead_code))]
fn clear_of_taskbar(win: Rect, monitor: Rect, work: Rect, border: i32) -> Option<(i32, i32)> {
    let (mut x, y) = (win.0, win.1.max(work.1));
    if work.2 < monitor.2 && win.2 > work.2 + border && win.2 <= monitor.2 + border {
        x = work.2 + border - (win.2 - win.0);
    }
    let left_bar = work.0 > monitor.0 && win.0 >= monitor.0 - border;
    let left_edge = work.0 - border;
    // 오른쪽에서 밀려 왼쪽 밖으로 나가는 넓은 창도 왼쪽 끝을 맞춘다
    if x < left_edge && (left_bar || x != win.0) {
        x = left_edge;
    }
    ((x, y) != (win.0, win.1)).then_some((x, y))
}

/// 창이 작업 표시줄에 가려졌으면 옮긴다. 창을 처음 띄우기 직전과 포커스를 받을 때 부른다.
#[cfg(windows)]
pub fn keep_visible<R: tauri::Runtime>(window: &tauri::Window<R>) {
    let placed_by_os = [
        window.is_maximized(),
        window.is_minimized(),
        window.is_fullscreen(),
    ];
    if placed_by_os.into_iter().any(|r| r.unwrap_or(true)) {
        return;
    }
    let (Ok(pos), Ok(outer), Ok(inner), Ok(Some(monitor))) = (
        window.outer_position(),
        window.outer_size(),
        window.inner_size(),
        window.current_monitor(),
    ) else {
        return;
    };
    let rect = |p: &tauri::PhysicalPosition<i32>, s: &tauri::PhysicalSize<u32>| {
        (p.x, p.y, p.x + s.width as i32, p.y + s.height as i32)
    };
    let area = monitor.work_area();
    let border = (outer.width as i32 - inner.width as i32) / 2;
    if let Some((x, y)) = clear_of_taskbar(
        rect(&pos, &outer),
        rect(monitor.position(), monitor.size()),
        rect(&area.position, &area.size),
        border,
    ) {
        tracing::info!(
            "작업 표시줄에 가려진 창을 옮김: ({}, {}) → ({x}, {y})",
            pos.x,
            pos.y
        );
        let _ = window.set_position(tauri::PhysicalPosition::new(x, y));
    }
}

#[cfg(test)]
mod tests {
    use super::clear_of_taskbar;

    const FHD: (i32, i32, i32, i32) = (0, 0, 1920, 1080);
    const TOP_BAR: (i32, i32, i32, i32) = (0, 48, 1920, 1080);

    #[test]
    fn title_bar_under_top_taskbar_moves_down() {
        assert_eq!(
            clear_of_taskbar((100, 0, 1300, 800), FHD, TOP_BAR, 7),
            Some((100, 48))
        );
        // 일부만 가려져도, 모니터 위로 벗어나도 내린다
        assert_eq!(
            clear_of_taskbar((100, 47, 1300, 800), FHD, TOP_BAR, 7),
            Some((100, 48))
        );
        assert_eq!(
            clear_of_taskbar((100, -30, 1300, 800), FHD, TOP_BAR, 7),
            Some((100, 48))
        );
        // 이미 아래에 있으면 그대로
        assert_eq!(
            clear_of_taskbar((100, 48, 1300, 848), FHD, TOP_BAR, 7),
            None
        );
    }

    #[test]
    fn side_taskbar_moves_only_windows_inside_the_monitor() {
        let left = (62, 0, 1920, 1080);
        // 왼쪽 끝에 맞춘 창(투명 테두리 7px 은 화면 밖): 작업 표시줄 옆에 맞춘다
        assert_eq!(
            clear_of_taskbar((-7, 0, 967, 1087), FHD, left, 7),
            Some((55, 0))
        );
        assert_eq!(clear_of_taskbar((55, 0, 1029, 1087), FHD, left, 7), None);
        // 화면 밖까지 끌어다 둔 창은 그대로
        assert_eq!(clear_of_taskbar((-300, 100, 900, 900), FHD, left, 7), None);

        let right = (0, 0, 1858, 1080);
        assert_eq!(
            clear_of_taskbar((953, 0, 1927, 1087), FHD, right, 7),
            Some((891, 0))
        );
        assert_eq!(
            clear_of_taskbar((1200, 100, 2400, 900), FHD, right, 7),
            None
        );
        // 작업 영역보다 넓은 창은 왼쪽 끝까지만 민다
        assert_eq!(
            clear_of_taskbar((40, 0, 1927, 1087), FHD, right, 7),
            Some((-7, 0))
        );
    }

    #[test]
    fn bottom_or_no_taskbar_changes_nothing() {
        let bottom = (0, 0, 1920, 1032);
        assert_eq!(
            clear_of_taskbar((100, 300, 1300, 1100), FHD, bottom, 7),
            None
        );
        // 자동 숨김: 작업 영역이 모니터와 같다
        assert_eq!(clear_of_taskbar((100, 0, 1300, 800), FHD, FHD, 7), None);
        assert_eq!(clear_of_taskbar((1200, 100, 2400, 900), FHD, FHD, 7), None);
    }

    /// 왼쪽·위에 놓인 보조 모니터는 좌표가 음수다
    #[test]
    fn second_monitor_with_negative_coordinates() {
        let monitor = (-2560, -300, 0, 1140);
        let work = (-2560, -240, 0, 1140);
        assert_eq!(
            clear_of_taskbar((-2000, -300, -800, 500), monitor, work, 7),
            Some((-2000, -240))
        );
        assert_eq!(
            clear_of_taskbar((-2000, -240, -800, 560), monitor, work, 7),
            None
        );
    }
}

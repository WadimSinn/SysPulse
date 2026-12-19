use crate::theme;
use eframe::egui;
use egui_plot::{Line, Plot};
use std::collections::{BTreeMap, VecDeque};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};
use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
};

const HISTORY: f64 = 10.0;
const MAX_SAMPLES: usize = 6_000;

#[derive(Default)]
pub struct GameMode {
    processes: Vec<(u32, String)>,
    selected: Option<u32>,
    capture: Option<Capture>,
    status: Option<String>,
    readiness: Readiness,
    process_filter: String,
}

#[derive(Default)]
enum Readiness {
    #[default]
    Unknown,
    Checking(Receiver<Result<(), String>>),
    Ready,
    Failed(String),
}

impl GameMode {
    pub fn show(&mut self, ui: &mut egui::Ui) {
        if let Some(capture) = self.capture.as_mut()
            && let Ok(Some(exit)) = capture.child.try_wait()
        {
            let parse_error = capture
                .frames
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .error
                .clone();
            self.status = Some(match parse_error {
                Some(error) => format!("Не удалось разобрать вывод PresentMon: {error}"),
                None if exit.success() => "Захват завершён".into(),
                None if exit.code() == Some(6) => {
                    self.readiness = Readiness::Failed(etw_denied());
                    "Windows отказала PresentMon в доступе к ETW. Для захвата запустите SysPulse от администратора или используйте учётную запись с доступом к журналам производительности.".into()
                }
                None => format!(
                    "PresentMon завершился с кодом {}. Проверьте доступ к ETW и запустите захват снова.",
                    exit.code().unwrap_or(-1)
                ),
            });
            self.capture = None;
        }
        ui.collapsing("Игровой режим", |ui| {
            let active = self.capture.is_some();
            if matches!(self.readiness, Readiness::Unknown) {
                self.check_readiness();
                self.reload_processes();
            }
            self.show_readiness(ui, active);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(!active, egui::Button::new("Обновить список программ"))
                    .clicked()
                {
                    self.reload_processes();
                }
                ui.add_enabled_ui(!active, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.process_filter)
                            .hint_text("Фильтр по имени или PID"),
                    );
                });
            });
            let query = self.process_filter.trim().to_ascii_lowercase();
            let filtered_processes = self
                .processes
                .iter()
                .filter(|(pid, name)| process_matches_filter(name, *pid, &query))
                .map(|(pid, name)| (*pid, name.clone()))
                .collect::<Vec<_>>();
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(!active, |ui| {
                    let label = self
                        .selected
                        .and_then(|pid| self.processes.iter().find(|entry| entry.0 == pid))
                        .map(|(pid, name)| format!("{name} · {pid}"))
                        .unwrap_or_else(|| "Выберите программу".into());
                    egui::ComboBox::from_id_salt("game-process")
                        .selected_text(label)
                        .show_ui(ui, |ui| {
                            for (pid, name) in &filtered_processes {
                                ui.selectable_value(
                                    &mut self.selected,
                                    Some(*pid),
                                    format!("{name} · {pid}"),
                                );
                            }
                            if filtered_processes.is_empty() {
                                ui.label("Нет программ по этому фильтру");
                            }
                        });
                });
                if active {
                    if ui.button("Остановить").clicked() {
                        self.capture = None;
                        self.status = Some("Захват остановлен".into());
                    }
                } else if let Some(pid) = self.selected
                    && ui
                        .add_enabled(
                            matches!(self.readiness, Readiness::Ready),
                            egui::Button::new("Начать захват"),
                        )
                        .clicked()
                {
                    match Capture::start(pid) {
                        Ok(capture) => {
                            self.capture = Some(capture);
                            self.status = None;
                        }
                        Err(error) => self.status = Some(error),
                    }
                }
            });
            if let Some(status) = &self.status {
                ui.colored_label(theme::MUTED, status);
            }
            if let Some(capture) = &self.capture {
                ui.ctx().request_repaint_after(Duration::from_millis(250));
                capture.show(ui);
            }
        });
    }

    fn check_readiness(&mut self) {
        let (sender, receiver) = mpsc::channel();
        self.readiness = Readiness::Checking(receiver);
        std::thread::spawn(move || {
            let _ = sender.send(check_presentmon());
        });
    }

    fn show_readiness(&mut self, ui: &mut egui::Ui, active: bool) {
        if let Readiness::Checking(receiver) = &self.readiness {
            match receiver.try_recv() {
                Ok(Ok(())) => self.readiness = Readiness::Ready,
                Ok(Err(error)) => self.readiness = Readiness::Failed(error),
                Err(TryRecvError::Disconnected) => {
                    self.readiness = Readiness::Failed("Проверка PresentMon прервалась.".into())
                }
                Err(TryRecvError::Empty) => {
                    ui.colored_label(theme::MUTED, "Проверка PresentMon и доступа к ETW…");
                    ui.ctx().request_repaint_after(Duration::from_millis(250));
                    return;
                }
            }
        }
        match &self.readiness {
            Readiness::Ready => {
                ui.colored_label(theme::RAM, "PresentMon готов к захвату");
            }
            Readiness::Failed(error) => {
                ui.colored_label(theme::MUTED, error);
            }
            _ => {}
        }
        if !active && ui.button("Проверить заново").clicked() {
            self.check_readiness();
        }
    }

    fn reload_processes(&mut self) {
        let windows = match visible_window_titles() {
            Ok(pids) => pids,
            Err(error) => {
                self.status = Some(format!("Не удалось получить список окон: {error}"));
                return;
            }
        };
        let mut sys = System::new();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing(),
        );
        self.processes = sys
            .processes()
            .values()
            .filter_map(|process| {
                let name = process.name().to_string_lossy();
                let pid = process.pid().as_u32();
                let title = windows.get(&pid)?;
                (pid != std::process::id()).then(|| (pid, format!("{title} · {name}")))
            })
            .collect();
        self.processes
            .sort_by_cached_key(|(pid, name)| (name.to_lowercase(), *pid));
        if !self
            .processes
            .iter()
            .any(|entry| Some(entry.0) == self.selected)
        {
            self.selected = None;
        }
    }
}

unsafe extern "system" fn collect_window_process(hwnd: HWND, data: LPARAM) -> i32 {
    if unsafe { IsWindowVisible(hwnd) } == 0 {
        return 1;
    }
    let mut buffer = [0_u16; 256];
    let length = unsafe { GetWindowTextW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32) };
    if length <= 0 {
        return 1;
    }
    let title = String::from_utf16_lossy(&buffer[..length as usize]);
    let title = title.trim();
    if title.is_empty() {
        return 1;
    }
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != 0 {
            (&mut *(data as *mut BTreeMap<u32, String>))
                .entry(pid)
                .or_insert_with(|| title.to_owned());
        }
    }
    1
}

fn visible_window_titles() -> Result<BTreeMap<u32, String>, String> {
    let mut windows = BTreeMap::new();
    let result = unsafe {
        EnumWindows(
            Some(collect_window_process),
            &mut windows as *mut BTreeMap<u32, String> as LPARAM,
        )
    };
    if result == 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(windows)
}

struct Capture {
    exe: PathBuf,
    session: String,
    child: Child,
    frames: Arc<Mutex<Frames>>,
    started_at: Instant,
}

#[derive(Default)]
struct Frames {
    latest: Option<Instant>,
    streams: BTreeMap<String, VecDeque<Frame>>,
    error: Option<String>,
    finished: bool,
}

#[derive(Clone, Copy)]
struct Frame {
    time: f64,
    ms: f64,
}

impl Capture {
    fn start(pid: u32) -> Result<Self, String> {
        let exe = presentmon_exe()?;
        let session = session_name();
        let started_at = Instant::now();
        let mut child = Command::new(&exe)
            .args([
                "--process_id",
                &pid.to_string(),
                "--session_name",
                &session,
                "--output_stdout",
                "--no_console_stats",
                "--v1_metrics",
                "--exclude_dropped",
                "--no_track_input",
                "--no_track_gpu",
                "--terminate_on_proc_exit",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|error| error.to_string())?;
        let stdout = child.stdout.take().expect("piped PresentMon stdout");
        let frames = Arc::new(Mutex::new(Frames::default()));
        let target = Arc::clone(&frames);
        std::thread::spawn(move || {
            let result = read_frames(stdout, |chain, frame| {
                target
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .record(chain, frame);
            });
            let mut frames = target
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            frames.error = result.err();
            frames.finished = true;
        });
        Ok(Self {
            exe,
            session,
            child,
            frames,
            started_at,
        })
    }

    fn show(&self, ui: &mut egui::Ui) {
        let frames = self
            .frames
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(error) = &frames.error {
            ui.colored_label(theme::DISK, format!("Ошибка вывода PresentMon: {error}"));
            return;
        }
        let Some((fps, last_ms, points)) = frames.view() else {
            let message = if self.started_at.elapsed() >= Duration::from_secs(10) {
                "Кадры не поступили за 10 секунд. Проверьте выбранный процесс и убедитесь, что игра активно отображает кадры."
            } else {
                "Ожидание отображённых кадров выбранной программы…"
            };
            ui.colored_label(theme::MUTED, message);
            return;
        };
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(theme::CPU, format!("{fps:.1} FPS"));
            ui.colored_label(theme::RAM, format!("{last_ms:.2} мс · последний кадр"));
        });
        Plot::new("game_frame_time")
            .height(155.0)
            .include_x(-HISTORY)
            .include_x(0.0)
            .include_y(0.0)
            .x_axis_label("Секунды до текущего кадра")
            .y_axis_label("мс")
            .allow_drag(false)
            .allow_zoom(false)
            .allow_scroll(false)
            .show(ui, |plot| {
                plot.line(Line::new("Время кадра", points).color(theme::CPU));
            });
    }
}

fn etw_denied() -> String {
    "Windows отказала PresentMon в доступе к ETW. Для захвата нужны права администратора или доступ к журналам производительности.".into()
}

fn presentmon_exe() -> Result<PathBuf, String> {
    let exe = std::env::current_exe()
        .map_err(|error| error.to_string())?
        .with_file_name("PresentMon.exe");
    if exe.is_file() {
        Ok(exe)
    } else {
        Err("Для захвата положите официальный PresentMon.exe рядом с SysPulse.exe.".into())
    }
}

fn session_name() -> String {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("SysPulse-{}-{stamp}", std::process::id())
}

fn check_presentmon() -> Result<(), String> {
    let exe = presentmon_exe()?;
    let session = session_name();
    let mut child = Command::new(&exe)
        .args([
            "--process_id",
            &std::process::id().to_string(),
            "--session_name",
            &session,
            "--no_csv",
            "--no_console_stats",
            "--no_track_input",
            "--no_track_gpu",
            "--timed",
            "1",
            "--terminate_after_timed",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|error| format!("Не удалось запустить PresentMon: {error}"))?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(exit)) if exit.success() => return Ok(()),
            Ok(Some(exit)) if exit.code() == Some(6) => return Err(etw_denied()),
            Ok(Some(exit)) => {
                return Err(format!(
                    "Проверка PresentMon завершилась с кодом {}.",
                    exit.code().unwrap_or(-1)
                ));
            }
            Ok(None) if start.elapsed() < Duration::from_secs(8) => {
                std::thread::sleep(Duration::from_millis(100))
            }
            _ => {
                finish_capture(&exe, &session, &mut child);
                return Err("PresentMon не завершил проверку за 8 секунд.".into());
            }
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }
        finish_capture(&self.exe, &self.session, &mut self.child);
    }
}

fn finish_capture(exe: &std::path::Path, session: &str, child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
    let cmd = Command::new(exe)
        .args(["--session_name", session, "--terminate_existing_session"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    if let Ok(mut cleanup) = cmd {
        std::thread::spawn(move || {
            let _ = cleanup.wait();
        });
    }
}

impl Frames {
    fn record(&mut self, chain: &str, frame: Frame) {
        self.latest = Some(Instant::now());
        self.streams.retain(|_, stream| {
            stream
                .back()
                .is_some_and(|last| last.time >= frame.time - HISTORY)
        });
        let stream = self.streams.entry(chain.into()).or_default();
        stream.push_back(frame);
        while stream.len() > MAX_SAMPLES
            || stream
                .front()
                .is_some_and(|first| first.time < frame.time - HISTORY)
        {
            stream.pop_front();
        }
    }

    fn active_stream(&self) -> Option<(f64, f64, &VecDeque<Frame>)> {
        if self.latest?.elapsed() > Duration::from_secs(2) {
            return None;
        }
        let now = self
            .streams
            .values()
            .filter_map(|stream| stream.back())
            .map(|frame| frame.time)
            .reduce(f64::max)?;
        let recent = |stream: &VecDeque<Frame>| {
            stream
                .iter()
                .rev()
                .take_while(|frame| frame.time >= now - 1.0)
                .count()
        };
        let best = self.streams.values().max_by_key(|stream| recent(stream))?;
        let mut count = 0;
        let mut elapsed = 0.0;
        for frame in best
            .iter()
            .rev()
            .take_while(|frame| frame.time >= now - 1.0)
        {
            count += 1;
            elapsed += frame.ms;
        }
        if count == 0 || elapsed <= 0.0 {
            return None;
        }
        Some((count as f64 * 1000.0 / elapsed, now, best))
    }

    fn view(&self) -> Option<(f64, f64, Vec<[f64; 2]>)> {
        let (fps, now, stream) = self.active_stream()?;
        Some((
            fps,
            stream.back()?.ms,
            stream
                .iter()
                .map(|frame| [frame.time - now, frame.ms])
                .collect(),
        ))
    }
}

fn read_frames(
    input: impl std::io::Read,
    mut on_frame: impl FnMut(&str, Frame),
) -> Result<(), String> {
    let mut csv = csv::Reader::from_reader(input);
    let headers = csv
        .headers()
        .map_err(|error| format!("заголовок CSV недоступен: {error}"))?;
    let column = |name: &str| {
        headers
            .iter()
            .position(|field| field.eq_ignore_ascii_case(name))
    };
    let (Some(chain), Some(time), Some(ms)) = (
        column("SwapChainAddress"),
        column("TimeInSeconds"),
        column("MsBetweenDisplayChange"),
    ) else {
        return Err(format!(
            "не найдены обязательные столбцы SwapChainAddress, TimeInSeconds или MsBetweenDisplayChange; получены: {}",
            headers.iter().collect::<Vec<_>>().join(", ")
        ));
    };
    for row in csv.records() {
        let row = row.map_err(|error| format!("ошибка строки CSV: {error}"))?;
        let (Some(chain), Some(time), Some(ms)) = (row.get(chain), row.get(time), row.get(ms))
        else {
            continue;
        };
        let (Ok(time), Ok(ms)) = (time.parse::<f64>(), ms.parse::<f64>()) else {
            continue;
        };
        if time.is_finite() && ms.is_finite() && ms > 0.0 {
            on_frame(chain, Frame { time, ms });
        }
    }
    Ok(())
}

fn process_matches_filter(name: &str, pid: u32, query: &str) -> bool {
    let query = query.trim().to_ascii_lowercase();
    query.is_empty()
        || name.to_ascii_lowercase().contains(&query)
        || pid.to_string().contains(&query)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_displayed_frame_intervals_without_adding_swap_chains() {
        let csv = b"Application,SwapChainAddress,TimeInSeconds,MsBetweenDisplayChange\n\"game,name.exe\",0x1,1.0,16.0\napp,0x1,1.02,16.0\napp,0x2,1.0,6.0\napp,0x2,1.02,NA\n";
        let mut frames = Frames::default();
        read_frames(&csv[..], |chain, frame| frames.record(chain, frame)).unwrap();
        let (fps, last, points) = frames.view().unwrap();
        assert_eq!((fps, last, points.len()), (62.5, 16.0, 2));
    }

    #[test]
    fn reads_presentmon_csv_columns_without_case_sensitivity() {
        let csv = b"swapchainaddress,timeinseconds,msbetweendisplaychange\n0x1,1.0,16.0\n";
        let mut frames = Frames::default();
        read_frames(&csv[..], |chain, frame| frames.record(chain, frame)).unwrap();
        assert_eq!(frames.view().unwrap().0, 62.5);
    }

    #[test]
    fn reports_missing_presentmon_csv_columns() {
        let csv = b"Application,ProcessID\nGame.exe,1234\n";
        let error = read_frames(&csv[..], |_, _| {}).unwrap_err();
        assert!(error.contains("SwapChainAddress"));
    }

    #[test]
    fn game_process_filter_matches_name_or_pid_case_insensitively() {
        assert!(process_matches_filter("GeometryDash.exe", 1760, "geometry"));
        assert!(process_matches_filter("Game.exe", 1760, "1760"));
        assert!(process_matches_filter("Game.exe", 1760, "  GAME "));
        assert!(!process_matches_filter("Game.exe", 1760, "steam"));
    }
}

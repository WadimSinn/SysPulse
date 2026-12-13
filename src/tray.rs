use eframe::CreationContext;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::error::Error;
use std::sync::{
    Arc,
    mpsc::{self, Receiver},
};
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IsIconic, SW_HIDE, SW_RESTORE, SW_SHOW, ShowWindow,
};

pub enum Action {
    Open,
    ToggleWidget,
    ReturnWidgetToScreen,
    Quit,
}

pub struct Tray {
    _icon: TrayIcon,
    actions: Receiver<Action>,
    panel: isize,
}

impl Tray {
    pub fn new(cc: &CreationContext<'_>) -> Result<Self, Box<dyn Error>> {
        let RawWindowHandle::Win32(window) = cc.window_handle()?.as_raw() else {
            return Err("Missing Win32 panel handle".into());
        };
        let hwnd = window.hwnd.get();
        let ctx = &cc.egui_ctx;
        let menu = Menu::new();
        let open = MenuItem::new("Открыть панель", true, None);
        let quit = MenuItem::new("Выйти из SysPulse", true, None);
        let widget = MenuItem::new("Показать или скрыть виджет", true, None);
        let return_widget = MenuItem::new("Вернуть виджет на экран", true, None);
        menu.append_items(&[&open, &widget, &return_widget, &quit])?;
        let image = crate::theme::pulse_icon();
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("SysPulse")
            .with_icon(Icon::from_rgba(image.rgba, image.width, image.height)?)
            .build()?;

        let (sender, actions) = mpsc::channel();
        let click_sender = sender.clone();
        let click_ctx = ctx.clone();
        TrayIconEvent::set_event_handler(Some(move |event| {
            if matches!(
                event,
                TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            ) {
                let _ = click_sender.send(Action::Open);
                restore_panel(hwnd);
                click_ctx.request_repaint();
            }
        }));

        let ctx = ctx.clone();
        let open_id = open.id().clone();
        let quit_id = quit.id().clone();
        let widget_id = widget.id().clone();
        let return_widget_id = return_widget.id().clone();
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            let action = if event.id == open_id {
                Action::Open
            } else if event.id == quit_id {
                Action::Quit
            } else if event.id == widget_id {
                Action::ToggleWidget
            } else if event.id == return_widget_id {
                Action::ReturnWidgetToScreen
            } else {
                return;
            };
            let _ = sender.send(action);
            restore_panel(hwnd);
            ctx.request_repaint();
        })));
        Ok(Self {
            _icon: icon,
            actions,
            panel: hwnd,
        })
    }

    pub fn next_action(&self) -> Option<Action> {
        self.actions.try_recv().ok()
    }

    pub fn hide_panel(&self) {
        // The menu callback may have shown the panel outside winit.
        unsafe { ShowWindow(self.panel as _, SW_HIDE) };
    }
}

pub(crate) fn restore_panel(hwnd: isize) {
    // Both the tray and widget callbacks run on the window thread.
    // Showing it here lets Windows schedule a paint for the hidden viewport.
    unsafe {
        let hwnd = hwnd as _;
        let command = if IsIconic(hwnd) != 0 {
            SW_RESTORE
        } else {
            SW_SHOW
        };
        ShowWindow(hwnd, command);
    }
}

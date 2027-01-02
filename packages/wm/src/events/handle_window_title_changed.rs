use tracing::info;
use wm_common::{try_warn, SubscribableEvent, WindowRuleEvent, WmEvent};
use wm_platform::NativeWindow;

use crate::{
  commands::window::run_window_rules,
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn handle_window_title_changed(
  native_window: &NativeWindow,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let found_window = state.window_from_native(native_window);

  if let Some(window) = found_window {
    let title = try_warn!(window.native().title());

    if window.native_properties().title == title {
      return Ok(());
    }

    window.update_native_properties(|properties| {
      properties.title = title;
    });

    info!("Window title changed: {window}");

    // Run window rules for title change events.
    if let Some(window) = run_window_rules(
      window,
      &WindowRuleEvent::TitleChange,
      state,
      config,
    )? {
      // Refresh ONLY the native tab bar overlay whenever a visible tiling
      // window's title changes on a displayed `Tabbed` workspace (zero
      // border/DWM/mouse-hook overhead).
      if window.is_tiling_window()
        && window
          .workspace()
          .is_some_and(|ws| ws.is_displayed() && ws.is_tabbed())
      {
        state.pending_sync.queue_tab_bar_update();
      }

      state.emit_event_lazy(
        &SubscribableEvent::WindowTitleChanged,
        || {
          Ok(WmEvent::WindowTitleChanged {
            window: window.to_dto()?,
          })
        },
      )?;
    }
  }

  Ok(())
}

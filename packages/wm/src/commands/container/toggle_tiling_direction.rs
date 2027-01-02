use anyhow::Context;
use wm_common::{
  SubscribableEvent, TilingDirection, TilingLayout, WmEvent,
};

use super::{flatten_split_container, wrap_in_split_container};
use crate::{
  models::{Container, DirectionContainer, SplitContainer, TilingWindow},
  traits::{CommonGetters, TilingDirectionGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Returns `true` for managed workspace layouts that own their own split
/// axes and must not be mutated by manual `toggle-tiling-direction`.
const fn is_managed_direction_layout(layout: TilingLayout) -> bool {
  matches!(
    layout,
    TilingLayout::Monocle
      | TilingLayout::Tabbed
      | TilingLayout::Columns
      | TilingLayout::MasterStack
      | TilingLayout::CenteredMaster
      | TilingLayout::Grid
      | TilingLayout::Scrolling
  )
}

pub fn toggle_tiling_direction(
  container: Container,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  // Managed layouts (`Monocle`, `Columns`, `MasterStack`) own their split
  // axes; ignore manual direction toggles so they cannot break invariants.
  if let Some(workspace) = container.workspace() {
    if is_managed_direction_layout(
      workspace.effective_layout(config.value.window_behavior.layout),
    ) {
      return Ok(());
    }
  }

  let direction_container = match container {
    Container::TilingWindow(tiling_window) => {
      toggle_window_direction(tiling_window, &config.value.gaps)
    }
    Container::Workspace(workspace) => {
      workspace
        .set_tiling_direction(workspace.tiling_direction().inverse());

      Ok(workspace.into())
    }
    // Can only toggle tiling direction from a tiling window or workspace.
    _ => return Ok(()),
  }?;

  state.emit_event_lazy(
    &SubscribableEvent::TilingDirectionChanged,
    || {
      Ok(WmEvent::TilingDirectionChanged {
        direction_container: direction_container.to_dto()?,
        new_tiling_direction: direction_container.tiling_direction(),
      })
    },
  )?;

  Ok(())
}

fn toggle_window_direction(
  tiling_window: TilingWindow,
  default_gaps: &wm_common::GapsConfig,
) -> anyhow::Result<DirectionContainer> {
  let parent = tiling_window
    .direction_container()
    .context("No direction container.")?;

  // If the window is an only child, then either change the tiling
  // direction of its parent workspace or flatten its parent split
  // container.
  if tiling_window.tiling_siblings().count() == 0 {
    return match parent {
      DirectionContainer::Workspace(workspace) => {
        workspace
          .set_tiling_direction(workspace.tiling_direction().inverse());

        Ok(workspace.into())
      }
      DirectionContainer::Split(split_container) => {
        flatten_split_container(split_container.clone())?;

        tiling_window
          .direction_container()
          .context("No direction container.")
      }
    };
  }

  // Create a new split container to wrap the window using the workspace's
  // effective gaps config.
  let gaps_config = parent.workspace().map_or_else(
    || default_gaps.clone(),
    |ws| ws.effective_gaps(default_gaps),
  );
  let split_container =
    SplitContainer::new(parent.tiling_direction().inverse(), gaps_config);

  wrap_in_split_container(
    &split_container,
    &parent.into(),
    &[tiling_window.into()],
  )?;

  Ok(split_container.into())
}

pub fn set_tiling_direction(
  container: Container,
  state: &mut WmState,
  config: &UserConfig,
  tiling_direction: &TilingDirection,
) -> anyhow::Result<()> {
  let direction_container = container
    .direction_container()
    .context("No direction container.")?;

  if direction_container.tiling_direction() == *tiling_direction {
    Ok(())
  } else {
    toggle_tiling_direction(container, state, config)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::models::{Monitor, Workspace};

  #[test]
  fn managed_layouts_block_manual_tiling_direction_toggle() {
    assert!(is_managed_direction_layout(TilingLayout::Monocle));
    assert!(is_managed_direction_layout(TilingLayout::Tabbed));
    assert!(is_managed_direction_layout(TilingLayout::Columns));
    assert!(is_managed_direction_layout(TilingLayout::MasterStack));
    assert!(!is_managed_direction_layout(TilingLayout::Manual));
    assert!(!is_managed_direction_layout(TilingLayout::Dwindle));
  }

  #[test]
  fn toggle_window_direction_flips_single_child_workspace_and_wraps_multi()
  {
    let w1 = TilingWindow::mock().call();
    let ws = Workspace::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![w1.clone().into()])
      .call();
    let _monitor = Monitor::mock().workspaces(vec![ws.clone()]).call();

    let gaps = wm_common::GapsConfig::default();
    let dir = toggle_window_direction(w1.clone(), &gaps).unwrap();
    assert_eq!(dir.tiling_direction(), TilingDirection::Vertical);
    assert_eq!(ws.tiling_direction(), TilingDirection::Vertical);

    // Adding a second sibling wraps `w1` in a perpendicular split.
    let w2 = TilingWindow::mock().call();
    crate::commands::container::attach_container(
      &w2.into(),
      &ws.clone().into(),
      None,
    )
    .unwrap();
    let split = toggle_window_direction(w1.clone(), &gaps).unwrap();
    assert_eq!(split.tiling_direction(), TilingDirection::Horizontal);
    assert_eq!(w1.parent().map(|p| p.id()), Some(split.id()));
  }
}

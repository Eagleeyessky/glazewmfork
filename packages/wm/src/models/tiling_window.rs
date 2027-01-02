use std::{
  cell::{Ref, RefCell, RefMut},
  collections::VecDeque,
  rc::Rc,
};

use anyhow::Context;
use uuid::Uuid;
use wm_common::{
  ActiveDrag, ContainerDto, DisplayState, GapsConfig, TilingDirection,
  WindowDto, WindowRuleConfig, WindowState,
};
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;
use wm_platform::{NativeWindow, Rect, RectDelta};

use crate::{
  impl_common_getters, impl_container_debug,
  impl_position_getters_as_resizable, impl_tiling_size_getters,
  impl_window_getters,
  models::{
    Container, DirectionContainer, InsertionTarget,
    NativeWindowProperties, NonTilingWindow, TilingContainer,
    WindowContainer,
  },
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters,
    TilingSizeGetters, WindowGetters,
  },
};

#[derive(Clone)]
pub struct TilingWindow(Rc<RefCell<TilingWindowInner>>);

#[allow(clippy::struct_excessive_bools)]
struct TilingWindowInner {
  id: Uuid,
  parent: Option<Container>,
  children: VecDeque<Container>,
  child_focus_order: VecDeque<Uuid>,
  tiling_size: f32,
  native: NativeWindow,
  native_properties: NativeWindowProperties,
  state: WindowState,
  prev_state: Option<WindowState>,
  display_state: DisplayState,
  border_delta: RectDelta,
  has_pending_dpi_adjustment: bool,
  floating_placement: Rect,
  has_custom_floating_placement: bool,
  gaps_config: GapsConfig,
  done_window_rules: Vec<WindowRuleConfig>,
  active_drag: Option<ActiveDrag>,
  is_sticky: bool,
  is_title_bar_hidden: bool,
}

impl TilingWindow {
  #[allow(clippy::too_many_arguments)]
  pub fn new(
    id: Option<Uuid>,
    native: NativeWindow,
    properties: NativeWindowProperties,
    prev_state: Option<WindowState>,
    border_delta: RectDelta,
    floating_placement: Rect,
    has_custom_floating_placement: bool,
    gaps_config: GapsConfig,
    done_window_rules: Vec<WindowRuleConfig>,
    active_drag: Option<ActiveDrag>,
  ) -> Self {
    let window = TilingWindowInner {
      id: id.unwrap_or_else(Uuid::new_v4),
      parent: None,
      children: VecDeque::new(),
      child_focus_order: VecDeque::new(),
      tiling_size: 1.0,
      native,
      native_properties: properties,
      state: WindowState::Tiling,
      prev_state,
      display_state: DisplayState::Shown,
      border_delta,
      has_pending_dpi_adjustment: false,
      floating_placement,
      has_custom_floating_placement,
      gaps_config,
      done_window_rules,
      active_drag,
      is_sticky: false,
      is_title_bar_hidden: false,
    };

    Self(Rc::new(RefCell::new(window)))
  }

  pub fn to_non_tiling(
    &self,
    state: WindowState,
    insertion_target: Option<InsertionTarget>,
  ) -> NonTilingWindow {
    let converted = NonTilingWindow::new(
      Some(self.id()),
      self.native().clone(),
      self.native_properties().clone(),
      state,
      Some(WindowState::Tiling),
      self.border_delta(),
      insertion_target,
      self.floating_placement(),
      self.has_custom_floating_placement(),
      self.done_window_rules(),
      self.active_drag(),
    );
    converted.set_display_state(self.display_state());
    converted
      .set_has_pending_dpi_adjustment(self.has_pending_dpi_adjustment());
    converted.set_is_sticky(self.is_sticky());
    converted.set_is_title_bar_hidden(self.is_title_bar_hidden());
    converted
  }

  pub fn to_dto(&self) -> anyhow::Result<ContainerDto> {
    let rect = self.to_rect()?;

    Ok(ContainerDto::Window(WindowDto {
      id: self.id(),
      parent_id: self.parent().map(|parent| parent.id()),
      has_focus: self.has_focus(None),
      tiling_size: Some(self.tiling_size()),
      width: rect.width(),
      height: rect.height(),
      x: rect.x(),
      y: rect.y(),
      state: self.state(),
      prev_state: self.prev_state(),
      display_state: self.display_state(),
      border_delta: self.border_delta(),
      floating_placement: self.floating_placement(),
      #[allow(clippy::cast_possible_wrap, clippy::unnecessary_cast)]
      handle: self.native().id().0 as isize,
      title: self.native_properties().title,
      #[cfg(target_os = "windows")]
      class_name: self.native_properties().class_name,
      process_name: self.native_properties().process_name,
      active_drag: self.active_drag(),
      is_sticky: self.is_sticky(),
      is_title_bar_hidden: self.is_title_bar_hidden(),
      #[cfg(target_os = "windows")]
      is_wm_layered: self.native().is_wm_layered(),
      #[cfg(not(target_os = "windows"))]
      is_wm_layered: false,
    }))
  }
}

impl_container_debug!(TilingWindow);
impl_common_getters!(TilingWindow);
impl_tiling_size_getters!(TilingWindow);
impl_position_getters_as_resizable!(TilingWindow);
impl_window_getters!(TilingWindow);

#[cfg(test)]
mod tests {
  use wm_common::{ContainerDto, FloatingStateConfig, GapsConfig};

  use super::*;
  use crate::models::{Monitor, Workspace};

  #[test]
  fn window_dto_exposes_and_preserves_sticky_and_title_bar_hidden() {
    let w = TilingWindow::mock().call();
    let ws = Workspace::mock()
      .tiling_containers(vec![w.clone().into()])
      .call();
    let _monitor = Monitor::mock().workspaces(vec![ws]).call();

    w.set_is_sticky(true);
    w.set_is_title_bar_hidden(true);

    let ContainerDto::Window(dto) = w.to_dto().unwrap() else {
      panic!("expected WindowDto");
    };
    assert!(dto.is_sticky);
    assert!(dto.is_title_bar_hidden);
    assert!(!dto.is_wm_layered);

    // Preserved across tiling -> non-tiling -> tiling conversions.
    let floating = w.to_non_tiling(
      WindowState::Floating(FloatingStateConfig::default()),
      None,
    );
    assert!(floating.is_sticky());
    assert!(floating.is_title_bar_hidden());

    let back_to_tiling = floating.to_tiling(GapsConfig::default());
    assert!(back_to_tiling.is_sticky());
    assert!(back_to_tiling.is_title_bar_hidden());
  }
}

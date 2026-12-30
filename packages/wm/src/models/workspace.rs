use std::{
  cell::{Ref, RefCell, RefMut},
  collections::VecDeque,
  rc::Rc,
};

use anyhow::Context;
use uuid::Uuid;
use wm_common::{
  ContainerDto, GapsConfig, TilingDirection, TilingLayout,
  WorkspaceConfig, WorkspaceDto,
};
use wm_platform::{Rect, RectDelta};

use crate::{
  impl_common_getters, impl_container_debug,
  impl_tiling_direction_getters,
  models::{
    Container, DirectionContainer, TilingContainer, WindowContainer,
  },
  traits::{CommonGetters, PositionGetters, TilingDirectionGetters},
};

#[derive(Clone)]
pub struct Workspace(Rc<RefCell<WorkspaceInner>>);

#[derive(Debug)]
struct WorkspaceInner {
  id: Uuid,
  parent: Option<Container>,
  children: VecDeque<Container>,
  child_focus_order: VecDeque<Uuid>,
  config: WorkspaceConfig,
  gaps_config: GapsConfig,
  tiling_direction: TilingDirection,
  default_layout: TilingLayout,
  default_master_ratio: f32,
  active_layout: Option<TilingLayout>,
  active_master_ratio: Option<f32>,
  prev_layout_before_monocle: Option<TilingLayout>,
  prev_layout_before_tabbed: Option<TilingLayout>,
  tab_bar_enabled: bool,
  tab_bar_height_px: u32,
  tab_bar_gap_px: u32,
}

impl Workspace {
  pub fn new(
    config: WorkspaceConfig,
    gaps_config: GapsConfig,
    tiling_direction: TilingDirection,
  ) -> Self {
    let workspace = WorkspaceInner {
      id: Uuid::new_v4(),
      parent: None,
      children: VecDeque::new(),
      child_focus_order: VecDeque::new(),
      config,
      gaps_config,
      tiling_direction,
      default_layout: TilingLayout::Manual,
      default_master_ratio: 0.55,
      active_layout: None,
      active_master_ratio: None,
      prev_layout_before_monocle: None,
      prev_layout_before_tabbed: None,
      tab_bar_enabled: true,
      tab_bar_height_px: 30,
      tab_bar_gap_px: 4,
    };

    Self(Rc::new(RefCell::new(workspace)))
  }

  /// Underlying config for the workspace.
  pub fn config(&self) -> WorkspaceConfig {
    self.0.borrow().config.clone()
  }

  /// Update the underlying config for the workspace.
  pub fn set_config(&self, config: WorkspaceConfig) {
    self.0.borrow_mut().config = config;
  }

  /// Whether the workspace is currently displayed by the parent monitor.
  pub fn is_displayed(&self) -> bool {
    self
      .monitor()
      .and_then(|monitor| monitor.displayed_workspace())
      .is_some_and(|workspace| workspace.id() == self.id())
  }

  pub fn set_gaps_config(&self, gaps_config: GapsConfig) {
    self.0.borrow_mut().gaps_config = gaps_config;
  }

  /// Returns the currently applied `GapsConfig` for this workspace.
  #[must_use]
  pub fn gaps_config(&self) -> GapsConfig {
    self.0.borrow().gaps_config.clone()
  }

  /// Resolves the effective `GapsConfig` for this workspace, applying any
  /// per-workspace `gaps` overrides on top of the global config.
  #[must_use]
  pub fn effective_gaps(&self, global_gaps: &GapsConfig) -> GapsConfig {
    self
      .0
      .borrow()
      .config
      .gaps
      .as_ref()
      .map_or_else(|| global_gaps.clone(), |ov| ov.resolve(global_gaps))
  }

  /// Resolves the preferred primary axis for `MasterStack` layout on this
  /// workspace, honoring `config.default_tiling_direction` or falling back
  /// to the monitor's orientation (vertical on portrait monitors).
  #[must_use]
  pub fn preferred_master_direction(&self) -> TilingDirection {
    if let Some(dir) =
      self.0.borrow().config.default_tiling_direction.clone()
    {
      return dir;
    }

    if let Some(monitor) = self.monitor() {
      let bounds = monitor.bounds();
      if bounds.height() > bounds.width() {
        return TilingDirection::Vertical;
      }
    }

    TilingDirection::Horizontal
  }

  /// Updates the global default layout mirrored from `UserConfig` (does
  /// not shadow per-workspace config or runtime overrides).
  pub fn set_default_layout(&self, layout: TilingLayout) {
    self.0.borrow_mut().default_layout = layout;
  }

  /// Updates the global default master ratio mirrored from `UserConfig`.
  pub fn set_default_master_ratio(&self, ratio: f32) {
    if ratio.is_finite() {
      self.0.borrow_mut().default_master_ratio = ratio.clamp(0.1, 0.9);
    }
  }

  /// Resolves the effective tiling layout for this workspace.
  #[must_use]
  pub fn effective_layout(
    &self,
    global_layout: TilingLayout,
  ) -> TilingLayout {
    let inner = self.0.borrow();
    inner
      .active_layout
      .or(inner.config.layout)
      .unwrap_or(global_layout)
  }

  /// Resolves the effective tiling layout using this workspace's mirrored
  /// global default layout.
  #[must_use]
  pub fn effective_layout_with_default(&self) -> TilingLayout {
    let inner = self.0.borrow();
    inner
      .active_layout
      .or(inner.config.layout)
      .unwrap_or(inner.default_layout)
  }

  /// Sets a runtime tiling layout override on this workspace.
  pub fn set_active_layout(&self, layout: TilingLayout) {
    self.0.borrow_mut().active_layout = Some(layout);
  }

  /// Clears any runtime tiling layout override so config defaults take
  /// effect again.
  pub fn clear_active_layout(&self) {
    self.0.borrow_mut().active_layout = None;
  }

  /// Whether this workspace is currently displaying in `Monocle` mode.
  #[must_use]
  pub fn is_monocle(&self) -> bool {
    self.effective_layout_with_default() == TilingLayout::Monocle
  }

  /// Whether this workspace is currently displaying in `Tabbed` mode.
  #[must_use]
  pub fn is_tabbed(&self) -> bool {
    self.effective_layout_with_default() == TilingLayout::Tabbed
  }

  /// Whether this workspace uses a full-pane stacked layout (`Monocle` or
  /// `Tabbed`) where tiling windows share the workspace canvas.
  #[must_use]
  pub fn is_monocle_or_tabbed(&self) -> bool {
    matches!(
      self.effective_layout_with_default(),
      TilingLayout::Monocle | TilingLayout::Tabbed
    )
  }

  /// Returns all tiling windows in deterministic left-to-right DFS
  /// pre-order traversal (unlike BFS `descendants()`), ensuring `Tabbed`
  /// and `Monocle` tab ordering matches visual tree order and never
  /// spontaneously scrambles when a nested split flattens.
  #[must_use]
  pub fn tiling_windows_in_order(&self) -> Vec<crate::models::TilingWindow> {
    fn collect_dfs(
      container: &Container,
      out: &mut Vec<crate::models::TilingWindow>,
    ) {
      let children = container.borrow_children();
      for child in children.iter() {
        match child {
          Container::TilingWindow(w) => out.push(w.clone()),
          Container::Split(_) => collect_dfs(child, out),
          _ => {}
        }
      }
    }

    let mut out = Vec::new();
    collect_dfs(&self.as_container(), &mut out);
    out
  }

  /// Mirrors the configured tab bar geometry metrics so `to_rect()` can
  /// reserve the top tab bar strip cleanly without requiring `&UserConfig`.
  pub fn set_tab_bar_metrics(
    &self,
    enabled: bool,
    height_px: u32,
    gap_px: u32,
  ) {
    let mut inner = self.0.borrow_mut();
    inner.tab_bar_enabled = enabled;
    inner.tab_bar_height_px = height_px;
    inner.tab_bar_gap_px = gap_px;
  }

  /// Returns the DPI-scaled tab bar height in physical pixels (or `0` when
  /// the tab bar is disabled).
  #[must_use]
  #[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
  )]
  pub fn scaled_tab_bar_height(&self) -> i32 {
    let (enabled, height_px) = {
      let inner = self.0.borrow();
      (inner.tab_bar_enabled, inner.tab_bar_height_px)
    };
    if !enabled || height_px == 0 {
      return 0;
    }
    let scale = self.monitor().map_or(1.0, |m| m.scale_factor());
    ((height_px as f32) * scale).round().max(1.0) as i32
  }

  /// Returns the DPI-scaled gap between the tab bar and tiled content.
  #[must_use]
  #[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
  )]
  pub fn scaled_tab_bar_gap(&self) -> i32 {
    let (enabled, gap_px) = {
      let inner = self.0.borrow();
      (inner.tab_bar_enabled, inner.tab_bar_gap_px)
    };
    if !enabled || gap_px == 0 {
      return 0;
    }
    let scale = self.monitor().map_or(1.0, |m| m.scale_factor());
    ((gap_px as f32) * scale).round().max(0.0) as i32
  }

  /// Computes the screen rect occupied by the native tab bar when this
  /// workspace is in `Tabbed` layout and the tab bar is enabled.
  pub fn tab_bar_rect(&self) -> anyhow::Result<Option<Rect>> {
    if !self.is_tabbed() {
      return Ok(None);
    }
    let h = self.scaled_tab_bar_height();
    if h <= 0 {
      return Ok(None);
    }
    let ws = self.to_rect()?;
    Ok(Some(Rect {
      left: ws.left,
      top: ws.top,
      right: ws.right,
      bottom: (ws.top + h).min(ws.bottom),
    }))
  }

  /// Computes the tiling window content rect in `Tabbed` layout (workspace
  /// rect inset at the top by the tab bar height + gap).
  pub fn tabbed_content_rect(&self) -> anyhow::Result<Rect> {
    let ws = self.to_rect()?;
    let h = self.scaled_tab_bar_height();
    if h <= 0 {
      return Ok(ws);
    }
    let gap = self.scaled_tab_bar_gap();
    let top = (ws.top + h + gap).min(ws.bottom - 1);
    Ok(Rect {
      left: ws.left,
      top,
      right: ws.right,
      bottom: ws.bottom,
    })
  }

  /// Gets the saved layout from before `toggle-monocle` was activated.
  #[must_use]
  pub fn prev_layout_before_monocle(&self) -> Option<TilingLayout> {
    self.0.borrow().prev_layout_before_monocle
  }

  /// Stores the layout to restore when exiting `toggle-monocle`.
  pub fn set_prev_layout_before_monocle(
    &self,
    layout: Option<TilingLayout>,
  ) {
    self.0.borrow_mut().prev_layout_before_monocle = layout;
  }

  /// Gets the saved layout from before `toggle-tabbed` was activated.
  #[must_use]
  pub fn prev_layout_before_tabbed(&self) -> Option<TilingLayout> {
    self.0.borrow().prev_layout_before_tabbed
  }

  /// Stores the layout to restore when exiting `toggle-tabbed`.
  pub fn set_prev_layout_before_tabbed(
    &self,
    layout: Option<TilingLayout>,
  ) {
    self.0.borrow_mut().prev_layout_before_tabbed = layout;
  }

  /// Sets a runtime master ratio override (`0.1..=0.9`) on this workspace.
  pub fn set_active_master_ratio(&self, ratio: f32) {
    if ratio.is_finite() {
      self.0.borrow_mut().active_master_ratio =
        Some(ratio.clamp(0.1, 0.9));
    }
  }

  /// Clears any runtime master ratio override so config defaults take
  /// effect again.
  pub fn clear_active_master_ratio(&self) {
    self.0.borrow_mut().active_master_ratio = None;
  }

  /// Resolves the effective master ratio (`0.1..=0.9`) for `master_stack`
  /// layouts, guarding against non-finite (`NaN`/`inf`) YAML values.
  #[must_use]
  pub fn effective_master_ratio(&self, global_ratio: f32) -> f32 {
    let inner = self.0.borrow();
    let raw = inner
      .active_master_ratio
      .or(inner.config.master_ratio)
      .unwrap_or(global_ratio);
    if raw.is_finite() {
      raw.clamp(0.1, 0.9)
    } else {
      0.55
    }
  }

  /// Resolves the effective master ratio using this workspace's mirrored
  /// global default master ratio.
  #[must_use]
  pub fn effective_master_ratio_with_default(&self) -> f32 {
    let default_ratio = self.0.borrow().default_master_ratio;
    self.effective_master_ratio(default_ratio)
  }

  /// Effective outer gaps for this workspace.
  ///
  /// Uses `single_window_outer_gap` when the workspace has at most a single
  /// tiling window (across all nested splits), otherwise falls back to
  /// `outer_gap`.
  pub fn outer_gaps(&self) -> RectDelta {
    let is_single_window = !self.has_multiple_tiling_windows();

    let gaps_config = &self.0.borrow().gaps_config;
    let gaps = if is_single_window {
      gaps_config
        .single_window_outer_gap
        .as_ref()
        .unwrap_or(&gaps_config.outer_gap)
    } else {
      &gaps_config.outer_gap
    };

    // TODO: Should this be scaled by the monitor's DPI?
    gaps.clone()
  }

  /// Gets the bounds of a workspace with the given outer gap config.
  fn workspace_rect_with_gap_config(
    &self,
    outer_gaps: &RectDelta,
  ) -> anyhow::Result<Rect> {
    let monitor =
      self.monitor().context("Workspace has no parent monitor.")?;

    let gaps_config = &self.0.borrow().gaps_config;
    let scale_factor = if gaps_config.scale_with_dpi {
      monitor.scale_factor()
    } else {
      1.
    };

    // Get the delta between the monitor's bounds and its working area
    // using zero-clone getters (avoids cloning device name strings on
    // every `to_rect()` call).
    let monitor_bounds = monitor.bounds();
    let working_area_delta = monitor.working_area().delta(&monitor_bounds);

    Ok(
      monitor_bounds
        // Scale the gaps if `scale_with_dpi` is enabled. Outer gap config
        // values can be a percentage (relative to the monitor bounds), so
        // the outer gap delta needs to be applied prior to the working
        // area delta.
        .apply_delta(&outer_gaps.inverse(), Some(scale_factor))
        .apply_delta(&working_area_delta, None),
    )
  }

  /// Gets the maximum bounds of a workspace considering both `outer_gap`
  /// and `single_window_outer_gap` config values.
  pub fn max_workspace_rect(&self) -> anyhow::Result<Rect> {
    let gaps_config = &self.0.borrow().gaps_config;

    // Get the workspace rect using `outer_gap`.
    let multi_window_rect =
      self.workspace_rect_with_gap_config(&gaps_config.outer_gap)?;

    let Some(single_gap) = &gaps_config.single_window_outer_gap else {
      return Ok(multi_window_rect);
    };

    // Get the workspace rect using `single_window_outer_gap`.
    let single_window_rect =
      self.workspace_rect_with_gap_config(single_gap)?;

    Ok(multi_window_rect.union(&single_window_rect))
  }

  pub fn to_dto(&self) -> anyhow::Result<ContainerDto> {
    let rect = self.to_rect()?;
    let config = self.config();

    let children = self
      .children()
      .iter()
      .map(CommonGetters::to_dto)
      .try_collect()?;

    Ok(ContainerDto::Workspace(WorkspaceDto {
      id: self.id(),
      name: config.name,
      display_name: config.display_name,
      parent_id: self.parent().map(|parent| parent.id()),
      children,
      child_focus_order: self.0.borrow().child_focus_order.clone().into(),
      has_focus: self.has_focus(None),
      is_displayed: self.is_displayed(),
      width: rect.width(),
      height: rect.height(),
      x: rect.x(),
      y: rect.y(),
      tiling_direction: self.tiling_direction(),
      layout: self.effective_layout_with_default(),
      master_ratio: self.effective_master_ratio_with_default(),
    }))
  }
}

impl_container_debug!(Workspace);
impl_common_getters!(Workspace);
impl_tiling_direction_getters!(Workspace);

impl PositionGetters for Workspace {
  fn to_rect(&self) -> anyhow::Result<Rect> {
    self.workspace_rect_with_gap_config(&self.outer_gaps())
  }
}

impl std::fmt::Display for Workspace {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(
      f,
      "Workspace(name={}, tiling_direction={:?})",
      self.config().name,
      self.tiling_direction(),
    )
  }
}

#[cfg(test)]
mod tests {
  use wm_common::GapsConfig;
  use wm_platform::LengthValue;

  use super::*;
  use crate::models::{Monitor, SplitContainer, TilingWindow};

  #[test]
  fn effective_master_ratio_guards_against_nan_and_infinity() {
    let ws = Workspace::mock().call();
    assert!((ws.effective_master_ratio(f32::NAN) - 0.55).abs() < 1e-6);
    assert!((ws.effective_master_ratio(f32::INFINITY) - 0.55).abs() < 1e-6);
    assert!((ws.effective_master_ratio(0.01) - 0.1).abs() < 1e-6);
    assert!((ws.effective_master_ratio(0.99) - 0.9).abs() < 1e-6);
  }

  #[test]
  fn outer_gaps_does_not_treat_single_split_with_two_windows_as_single_window()
  {
    let w1 = TilingWindow::mock().call();
    let w2 = TilingWindow::mock().call();
    let split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![w1.into(), w2.into()])
      .call();
    let ws = Workspace::mock()
      .tiling_containers(vec![split.into()])
      .call();
    let _monitor = Monitor::mock().workspaces(vec![ws.clone()]).call();

    let outer = RectDelta::new(
      LengthValue::from_px(20),
      LengthValue::from_px(20),
      LengthValue::from_px(20),
      LengthValue::from_px(20),
    );
    ws.set_gaps_config(GapsConfig {
      outer_gap: outer.clone(),
      single_window_outer_gap: Some(RectDelta::zero()),
      ..GapsConfig::default()
    });

    assert_eq!(ws.outer_gaps(), outer);
  }

  #[test]
  fn tab_bar_metrics_scale_with_monitor_dpi_and_disable_cleanly() {
    let ws = Workspace::mock().call();
    let _monitor = Monitor::mock()
      .bounds(Rect::from_xy(0, 0, 2560, 1440))
      .working_area(Rect::from_xy(0, 0, 2560, 1440))
      .scale_factor(1.5)
      .workspaces(vec![ws.clone()])
      .call();

    ws.set_active_layout(TilingLayout::Tabbed);
    ws.set_tab_bar_metrics(true, 30, 4);

    assert_eq!(ws.scaled_tab_bar_height(), 45);
    assert_eq!(ws.scaled_tab_bar_gap(), 6);
    assert_eq!(
      ws.tab_bar_rect().unwrap(),
      Some(Rect::from_xy(0, 0, 2560, 45))
    );
    assert_eq!(
      ws.tabbed_content_rect().unwrap(),
      Rect::from_xy(0, 51, 2560, 1389)
    );

    // Disabling tab bar gives 100% height back to tiled content.
    ws.set_tab_bar_metrics(false, 30, 4);
    assert_eq!(ws.tab_bar_rect().unwrap(), None);
    assert_eq!(
      ws.tabbed_content_rect().unwrap(),
      Rect::from_xy(0, 0, 2560, 1440)
    );
  }

  #[test]
  fn tiling_windows_in_order_preserves_dfs_visual_order_across_splits() {
    // Tree: WS[ Split[w1, w2], w3 ]
    // BFS `descendants()` yields `[w3, w1, w2]`, scrambling tab order.
    // DFS `tiling_windows_in_order()` MUST yield `[w1, w2, w3]`.
    let w1 = TilingWindow::mock().call();
    let w2 = TilingWindow::mock().call();
    let w3 = TilingWindow::mock().call();
    let split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![w1.clone().into(), w2.clone().into()])
      .call();
    let ws = Workspace::mock()
      .tiling_containers(vec![split.into(), w3.clone().into()])
      .call();

    let ordered_ids: Vec<Uuid> = ws
      .tiling_windows_in_order()
      .into_iter()
      .map(|w| w.id())
      .collect();
    assert_eq!(ordered_ids, vec![w1.id(), w2.id(), w3.id()]);
  }
}

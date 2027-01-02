use ambassador::delegatable_trait;
use wm_platform::Rect;

#[delegatable_trait]
pub trait PositionGetters {
  fn to_rect(&self) -> anyhow::Result<Rect>;
}

/// Implements the `PositionGetters` trait for tiling containers that can
/// be resized. This is used by `SplitContainer` and `TilingWindow`.
///
/// Expects that the struct has a wrapping `RefCell` containing a struct
/// with an `id` and a `parent` field.
#[macro_export]
macro_rules! impl_position_getters_as_resizable {
  ($struct_name:ident) => {
    impl PositionGetters for $struct_name {
      fn to_rect(&self) -> anyhow::Result<Rect> {
        // Non-destructive workspace-computed layouts (`Monocle`, `Tabbed`,
        // `CenteredMaster`, `Grid`, `Scrolling`) compute exact geometry
        // directly from `Workspace` while leaving the underlying split
        // tree and `tiling_size` proportions completely intact.
        if let Some(workspace) = self.workspace() {
          if let Some(rect) =
            workspace.computed_tiling_rect_for(self.id())?
          {
            return Ok(rect);
          }
        }

        let parent = self
          .parent()
          .and_then(|parent| parent.as_direction_container().ok())
          .context("Parent does not have a tiling direction.")?;

        let parent_rect = parent.to_rect()?;

        let (horizontal_gap, vertical_gap) = self.inner_gaps()?;
        let tiling_direction = parent.tiling_direction();
        let inner_gap = match tiling_direction {
          TilingDirection::Vertical => vertical_gap,
          TilingDirection::Horizontal => horizontal_gap,
        };

        let tiling_children = parent.tiling_children().collect::<Vec<_>>();
        let sibling_count = tiling_children.len().saturating_sub(1);

        #[allow(
          clippy::cast_precision_loss,
          clippy::cast_possible_truncation,
          clippy::cast_possible_wrap
        )]
        let available_length = match tiling_direction {
          TilingDirection::Vertical => {
            parent_rect.height() - inner_gap * sibling_count as i32
          }
          TilingDirection::Horizontal => {
            parent_rect.width() - inner_gap * sibling_count as i32
          }
        };

        // Compute offset in a single linear pass over preceding tiling
        // siblings rather than recursing into `prev_sibling.to_rect()`,
        // avoiding O(N^2) / exponential recalculation of ancestor rects.
        let mut offset = 0i32;
        for child in &tiling_children {
          if child.id() == self.id() {
            break;
          }

          #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation
          )]
          let child_length =
            (available_length as f32 * child.tiling_size()).round() as i32;
          offset += child_length + inner_gap;
        }

        #[allow(
          clippy::cast_precision_loss,
          clippy::cast_possible_truncation
        )]
        let length =
          (available_length as f32 * self.tiling_size()).round() as i32;

        let (x, y, width, height) = match tiling_direction {
          TilingDirection::Vertical => (
            parent_rect.x(),
            parent_rect.y() + offset,
            parent_rect.width(),
            length,
          ),
          TilingDirection::Horizontal => (
            parent_rect.x() + offset,
            parent_rect.y(),
            length,
            parent_rect.height(),
          ),
        };

        Ok(Rect::from_xy(x, y, width, height))
      }
    }
  };
}

#[cfg(test)]
mod tests {
  use wm_common::{GapsConfig, TilingDirection};
  use wm_platform::{LengthValue, Rect};

  use super::*;
  use crate::models::{Monitor, TilingWindow, Workspace};

  #[test]
  fn vertical_and_horizontal_tiling_rects_are_consistent_and_rounded() {
    let gaps = GapsConfig {
      inner_gap: LengthValue::from_px(10),
      ..GapsConfig::default()
    };

    let w1 = TilingWindow::mock()
      .tiling_size(1.0 / 3.0)
      .gaps_config(gaps.clone())
      .call();
    let w2 = TilingWindow::mock()
      .tiling_size(1.0 / 3.0)
      .gaps_config(gaps.clone())
      .call();
    let w3 = TilingWindow::mock()
      .tiling_size(1.0 / 3.0)
      .gaps_config(gaps.clone())
      .call();

    let ws = Workspace::mock()
      .tiling_direction(TilingDirection::Vertical)
      .gaps_config(gaps)
      .tiling_containers(vec![
        w1.clone().into(),
        w2.clone().into(),
        w3.clone().into(),
      ])
      .call();
    let _monitor = Monitor::mock()
      .bounds(Rect::from_xy(0, 0, 1000, 1000))
      .working_area(Rect::from_xy(0, 0, 1000, 1000))
      .workspaces(vec![ws])
      .call();

    let r1 = w1.to_rect().unwrap();
    let r2 = w2.to_rect().unwrap();
    let r3 = w3.to_rect().unwrap();

    // Available height: 1000 - 2 * 10 = 980; 980 / 3 = 326.67 -> rounds to
    // 327.
    assert_eq!(r1.y(), 0);
    assert_eq!(r1.height(), 327);
    assert_eq!(r2.y(), 337);
    assert_eq!(r2.height(), 327);
    assert_eq!(r3.y(), 674);
    assert_eq!(r3.height(), 327);
  }
}

use crate::{
  models::TilingContainer,
  traits::{CommonGetters, TilingSizeGetters, MIN_TILING_SIZE},
};

pub fn resize_tiling_container(
  container_to_resize: &TilingContainer,
  target_size: f32,
) {
  if !target_size.is_finite() {
    return;
  }

  let tiling_siblings =
    container_to_resize.tiling_siblings().collect::<Vec<_>>();

  // Ignore cases where the container is the only child.
  if tiling_siblings.is_empty() {
    container_to_resize.set_tiling_size(1.);
    return;
  }

  // Prevent the container from being smaller than the minimum size, and
  // larger than the space available from sibling containers.
  #[allow(clippy::cast_precision_loss)]
  let max_size = (1. - (tiling_siblings.len() as f32 * MIN_TILING_SIZE))
    .max(MIN_TILING_SIZE);
  let clamped_target_size = target_size.clamp(MIN_TILING_SIZE, max_size);

  let size_delta = clamped_target_size - container_to_resize.tiling_size();
  container_to_resize.set_tiling_size(clamped_target_size);

  // Get available tiling size amongst siblings.
  let available_size =
    tiling_siblings.iter().fold(0.0, |sum, container| {
      sum + (container.tiling_size() - MIN_TILING_SIZE).max(0.0)
    });

  #[allow(clippy::cast_precision_loss)]
  let equal_delta = size_delta / tiling_siblings.len() as f32;

  // Distribute the available tiling size amongst its siblings.
  for sibling in &tiling_siblings {
    // Get percentage of resize that affects this container. Siblings are
    // resized in proportion to their current size (i.e. larger containers
    // are shrunk more). Fall back to equal distribution when all siblings
    // are at `MIN_TILING_SIZE` to avoid `0.0 / 0.0` (`NaN`).
    let sibling_delta = if available_size > f32::EPSILON {
      let resize_factor = (sibling.tiling_size() - MIN_TILING_SIZE)
        .max(0.0)
        / available_size;
      resize_factor * size_delta
    } else {
      equal_delta
    };

    sibling.set_tiling_size(
      (sibling.tiling_size() - sibling_delta).max(MIN_TILING_SIZE),
    );
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::models::{Monitor, TilingWindow, Workspace};

  #[test]
  fn resize_when_sibling_at_min_size_avoids_nan() {
    let w1 = TilingWindow::mock().call();
    let w2 = TilingWindow::mock().call();
    let ws = Workspace::mock()
      .tiling_containers(vec![w1.clone().into(), w2.clone().into()])
      .call();
    let _monitor = Monitor::mock().workspaces(vec![ws]).call();

    // Set asymmetric sizes AFTER `Workspace::mock` (which normalizes to
    // 0.5/0.5 on attach) so the `available_size <= f32::EPSILON` branch
    // is actually exercised.
    w1.set_tiling_size(1.0 - MIN_TILING_SIZE);
    w2.set_tiling_size(MIN_TILING_SIZE);

    resize_tiling_container(&w1.clone().into(), 0.5);

    assert!(w1.tiling_size().is_finite());
    assert!(w2.tiling_size().is_finite());
    assert!((w1.tiling_size() - 0.5).abs() < 1e-5);
    assert!((w2.tiling_size() - 0.5).abs() < 1e-5);
  }

  #[test]
  fn resize_ignores_non_finite_target_size() {
    let w1 = TilingWindow::mock().call();
    let w2 = TilingWindow::mock().call();
    let ws = Workspace::mock()
      .tiling_containers(vec![w1.clone().into(), w2.clone().into()])
      .call();
    let _monitor = Monitor::mock().workspaces(vec![ws]).call();

    resize_tiling_container(&w1.clone().into(), f32::NAN);
    resize_tiling_container(&w1.clone().into(), f32::INFINITY);
    resize_tiling_container(&w1.clone().into(), f32::NEG_INFINITY);

    assert!((w1.tiling_size() - 0.5).abs() < 1e-5);
    assert!((w2.tiling_size() - 0.5).abs() < 1e-5);
  }
}

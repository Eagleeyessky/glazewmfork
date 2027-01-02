use std::{
  cell::{Ref, RefMut},
  collections::VecDeque,
};

use ambassador::delegatable_trait;
use uuid::Uuid;
use wm_common::ContainerDto;

use crate::models::{
  Container, DirectionContainer, Monitor, TilingContainer,
  WindowContainer, Workspace,
};

#[delegatable_trait]
pub trait CommonGetters {
  /// A unique identifier for the container.
  fn id(&self) -> Uuid;

  fn as_container(&self) -> Container;

  fn as_tiling_container(&self) -> anyhow::Result<TilingContainer>;

  fn as_window_container(&self) -> anyhow::Result<WindowContainer>;

  fn as_direction_container(&self) -> anyhow::Result<DirectionContainer>;

  fn to_dto(&self) -> anyhow::Result<ContainerDto>;

  fn borrow_parent(&self) -> Ref<'_, Option<Container>>;

  fn borrow_parent_mut(&self) -> RefMut<'_, Option<Container>>;

  fn borrow_children(&self) -> Ref<'_, VecDeque<Container>>;

  fn borrow_children_mut(&self) -> RefMut<'_, VecDeque<Container>>;

  fn borrow_child_focus_order(&self) -> Ref<'_, VecDeque<Uuid>>;

  fn borrow_child_focus_order_mut(&self) -> RefMut<'_, VecDeque<Uuid>>;

  /// Gets the parent container, unless this container is the root.
  fn parent(&self) -> Option<Container> {
    self.borrow_parent().clone()
  }

  /// Direct children of this container.
  fn children(&self) -> VecDeque<Container> {
    self.borrow_children().clone()
  }

  /// Number of children that this container has.
  fn child_count(&self) -> usize {
    self.borrow_children().len()
  }

  /// Whether this container has any direct children.
  fn has_children(&self) -> bool {
    !self.borrow_children().is_empty()
  }

  /// Whether this container is detached from the tree (i.e. it does not
  /// have a parent).
  fn is_detached(&self) -> bool {
    self.borrow_parent().as_ref().is_none()
  }

  /// Index of this container amongst its siblings.
  ///
  /// Returns 0 if the container has no parent.
  fn index(&self) -> usize {
    self
      .borrow_parent()
      .as_ref()
      .and_then(|parent| {
        parent
          .borrow_children()
          .iter()
          .position(|child| child.id() == self.id())
      })
      .unwrap_or(0)
  }

  /// Gets child container with the given ID.
  fn child_by_id(&self, child_id: &Uuid) -> Option<Container> {
    self
      .borrow_children()
      .iter()
      .find(|child| &child.id() == child_id)
      .cloned()
  }

  fn tiling_children(
    &self,
  ) -> Box<dyn Iterator<Item = TilingContainer> + '_> {
    Box::new(
      self
        .children()
        .into_iter()
        .filter_map(|container| container.try_into().ok()),
    )
  }

  fn descendants(&self) -> Descendants {
    Descendants {
      stack: self.children(),
    }
  }

  fn self_and_descendants(&self) -> Descendants {
    let mut stack = self.children();
    stack.push_front(self.as_container());
    Descendants { stack }
  }

  /// Children in order of last focus.
  fn child_focus_order(&self) -> Box<dyn Iterator<Item = Container> + '_> {
    let focus_order: Vec<Uuid> =
      self.borrow_child_focus_order().iter().copied().collect();

    Box::new(
      focus_order
        .into_iter()
        .filter_map(|child_id| self.child_by_id(&child_id)),
    )
  }

  /// Fast zero-allocation lookup for the single highest-priority focused
  /// leaf descendant (equivalent to `descendant_focus_order().next()`).
  fn first_focused_descendant(&self) -> Option<Container> {
    let mut current = self.as_container();
    let root_id = self.id();

    loop {
      if current.id() != root_id && !current.has_children() {
        return Some(current);
      }

      let next_child = {
        let order = current.borrow_child_focus_order();
        let children = current.borrow_children();
        order
          .iter()
          .find_map(|id| children.iter().find(|c| c.id() == *id).cloned())
      };

      current = next_child?;
    }
  }

  /// Zero-allocation DFS lookup for the highest-priority focused leaf
  /// descendant that is NOT filtered out by `should_skip`.
  ///
  /// When a `Workspace` has children in `child_focus_order` but *every*
  /// child is skipped (e.g. sole hidden scratchpad or sole minimized
  /// window), returns the `Workspace` itself so focus resets cleanly to
  /// the desktop rather than resurrecting a hidden scratchpad.
  fn first_focused_descendant_skipping(
    &self,
    should_skip: &dyn Fn(&Container) -> bool,
  ) -> Option<Container> {
    fn dfs(
      node: &Container,
      root_id: Uuid,
      should_skip: &dyn Fn(&Container) -> bool,
    ) -> Option<Container> {
      if node.id() != root_id && should_skip(node) {
        return None;
      }

      if !node.has_children() {
        return (node.id() != root_id).then(|| node.clone());
      }

      let order = node.borrow_child_focus_order();
      let children = node.borrow_children();
      for child_id in order.iter() {
        if let Some(child) = children.iter().find(|c| c.id() == *child_id)
        {
          if let Some(found) = dfs(child, root_id, should_skip) {
            return Some(found);
          }
        }
      }

      if node.id() != root_id && node.is_workspace() {
        return Some(node.clone());
      }

      None
    }

    dfs(&self.as_container(), self.id(), should_skip)
  }

  /// Zero-allocation DFS lookup for a container (including `self`) by
  /// `Uuid`.
  fn find_descendant_by_id(&self, target_id: Uuid) -> Option<Container> {
    if self.id() == target_id {
      return Some(self.as_container());
    }
    let children = self.borrow_children();
    for child in children.iter() {
      if let Some(found) = child.find_descendant_by_id(target_id) {
        return Some(found);
      }
    }
    None
  }

  /// Zero-allocation DFS lookup for a managed window matching `window_id`.
  fn find_window_by_native_id(
    &self,
    window_id: wm_platform::WindowId,
  ) -> Option<WindowContainer> {
    use crate::traits::WindowGetters;

    let children = self.borrow_children();
    for child in children.iter() {
      match child {
        Container::TilingWindow(w) if w.native().id() == window_id => {
          return Some(w.clone().into());
        }
        Container::NonTilingWindow(w) if w.native().id() == window_id => {
          return Some(w.clone().into());
        }
        _ => {
          if let Some(found) = child.find_window_by_native_id(window_id) {
            return Some(found);
          }
        }
      }
    }
    None
  }

  /// Zero-allocation check for whether any descendant window currently
  /// has an active drag.
  #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
  fn has_active_drag_descendant(&self) -> bool {
    use crate::traits::WindowGetters;

    let children = self.borrow_children();
    for child in children.iter() {
      match child {
        Container::TilingWindow(w) if w.active_drag().is_some() => {
          return true;
        }
        Container::NonTilingWindow(w) if w.active_drag().is_some() => {
          return true;
        }
        _ if child.has_active_drag_descendant() => return true,
        _ => {}
      }
    }
    false
  }

  /// Zero-allocation check for whether this subtree contains at least 2
  /// tiling windows (stops immediately on the 2nd match).
  fn has_multiple_tiling_windows(&self) -> bool {
    fn count_up_to_two(container: &Container, count: &mut usize) -> bool {
      let children = container.borrow_children();
      for child in children.iter() {
        if child.is_tiling_window() {
          *count += 1;
          if *count >= 2 {
            return true;
          }
        } else if child.has_children() && count_up_to_two(child, count) {
          return true;
        }
      }
      false
    }

    let mut count = 0;
    count_up_to_two(&self.as_container(), &mut count)
  }

  /// Leaf nodes (i.e. windows and workspaces) in order of last focus.
  fn descendant_focus_order(
    &self,
  ) -> Box<dyn Iterator<Item = Container> + '_> {
    let mut stack = Vec::new();
    stack.push(self.as_container());

    Box::new(std::iter::from_fn(move || {
      while let Some(current) = stack.pop() {
        // Get containers that have no children. Descendant also cannot be
        // the container itself.
        if current.id() != self.id() && !current.has_children() {
          return Some(current);
        }

        // Reverse the child focus order so that the first element is
        // pushed last and popped first.
        for focus_child_id in
          current.borrow_child_focus_order().iter().rev()
        {
          if let Some(focus_child) = current.child_by_id(focus_child_id) {
            stack.push(focus_child);
          }
        }
      }

      None
    }))
  }

  fn siblings(&self) -> Box<dyn Iterator<Item = Container> + '_> {
    Box::new(
      self
        .parent()
        .into_iter()
        .flat_map(|parent| parent.children())
        .filter(move |sibling| sibling.id() != self.id()),
    )
  }

  fn self_and_siblings(&self) -> Box<dyn Iterator<Item = Container> + '_> {
    Box::new(
      self
        .parent()
        .into_iter()
        .flat_map(|parent| parent.children()),
    )
  }

  fn prev_siblings(&self) -> Box<dyn Iterator<Item = Container> + '_> {
    Box::new(
      self
        .self_and_siblings()
        .collect::<Vec<_>>()
        .into_iter()
        .take(self.index())
        .rev(),
    )
  }

  fn next_siblings(&self) -> Box<dyn Iterator<Item = Container> + '_> {
    Box::new(
      self
        .self_and_siblings()
        .collect::<Vec<_>>()
        .into_iter()
        .skip(self.index() + 1),
    )
  }

  fn tiling_siblings(
    &self,
  ) -> Box<dyn Iterator<Item = TilingContainer> + '_> {
    Box::new(
      self
        .siblings()
        .filter_map(|container| container.try_into().ok()),
    )
  }

  fn ancestors(&self) -> Ancestors {
    Ancestors {
      start: self.parent(),
    }
  }

  fn self_and_ancestors(&self) -> Ancestors {
    Ancestors {
      start: Some(self.as_container()),
    }
  }

  /// Workspace that this container belongs to.
  ///
  /// Note that this might return the container itself.
  fn workspace(&self) -> Option<Workspace> {
    self
      .self_and_ancestors()
      .find_map(|container| container.as_workspace().cloned())
  }

  /// Monitor that this container belongs to.
  ///
  /// Note that this might return the container itself.
  fn monitor(&self) -> Option<Monitor> {
    self
      .self_and_ancestors()
      .find_map(|container| container.as_monitor().cloned())
  }

  /// Nearest direction container (i.e. split container or workspace) that
  /// this container belongs to.
  ///
  /// Note that this might return the container itself.
  fn direction_container(&self) -> Option<DirectionContainer> {
    self
      .self_and_ancestors()
      .find_map(|container| container.try_into().ok())
  }

  /// Index of this container in parent's child focus order.
  ///
  /// Returns 0 if the container has no parent.
  fn focus_index(&self) -> usize {
    self
      .parent()
      .and_then(|parent| {
        parent
          .borrow_child_focus_order()
          .iter()
          .position(|id| id == &self.id())
      })
      .unwrap_or(0)
  }

  /// Whether this container or a descendant has focus.
  ///
  /// If `end_ancestor` is provided, then the check for focus will be up to
  /// and including the `end_ancestor`.
  fn has_focus(&self, end_ancestor: Option<Container>) -> bool {
    self
      .self_and_ancestors()
      .take_while(|ancestor| end_ancestor.as_ref() != Some(ancestor))
      .chain(end_ancestor.clone())
      .all(|ancestor| ancestor.focus_index() == 0)
  }
}

/// An iterator over ancestors of a given container.
pub struct Ancestors {
  start: Option<Container>,
}

impl Iterator for Ancestors {
  type Item = Container;

  fn next(&mut self) -> Option<Container> {
    self.start.take().inspect(|container| {
      self.start = container.parent();
    })
  }
}

/// An iterator over descendants of a given container.
pub struct Descendants {
  stack: VecDeque<Container>,
}

impl Iterator for Descendants {
  type Item = Container;

  fn next(&mut self) -> Option<Container> {
    if let Some(container) = self.stack.pop_front() {
      self.stack.extend(container.children());
      return Some(container);
    }
    None
  }
}

/// Implements the `CommonGetters` trait for a given struct.
///
/// Expects that the struct has a wrapping `RefCell` containing a struct
/// with an `id`, `parent`, `children`, and `child_focus_order` field.
#[macro_export]
macro_rules! impl_common_getters {
  ($struct_name:ident) => {
    impl CommonGetters for $struct_name {
      fn id(&self) -> Uuid {
        self.0.borrow().id
      }

      fn as_container(&self) -> Container {
        self.clone().into()
      }

      fn as_tiling_container(&self) -> anyhow::Result<TilingContainer> {
        TryInto::<TilingContainer>::try_into(self.as_container())
          .map_err(anyhow::Error::msg)
      }

      fn as_window_container(&self) -> anyhow::Result<WindowContainer> {
        TryInto::<WindowContainer>::try_into(self.as_container())
          .map_err(anyhow::Error::msg)
      }

      fn as_direction_container(
        &self,
      ) -> anyhow::Result<DirectionContainer> {
        TryInto::<DirectionContainer>::try_into(self.as_container())
          .map_err(anyhow::Error::msg)
      }

      fn to_dto(&self) -> anyhow::Result<ContainerDto> {
        self.to_dto()
      }

      fn borrow_parent(&self) -> Ref<'_, Option<Container>> {
        Ref::map(self.0.borrow(), |inner| &inner.parent)
      }

      fn borrow_parent_mut(&self) -> RefMut<'_, Option<Container>> {
        RefMut::map(self.0.borrow_mut(), |inner| &mut inner.parent)
      }

      fn borrow_children(&self) -> Ref<'_, VecDeque<Container>> {
        Ref::map(self.0.borrow(), |inner| &inner.children)
      }

      fn borrow_children_mut(&self) -> RefMut<'_, VecDeque<Container>> {
        RefMut::map(self.0.borrow_mut(), |inner| &mut inner.children)
      }

      fn borrow_child_focus_order(&self) -> Ref<'_, VecDeque<Uuid>> {
        Ref::map(self.0.borrow(), |inner| &inner.child_focus_order)
      }

      fn borrow_child_focus_order_mut(
        &self,
      ) -> RefMut<'_, VecDeque<Uuid>> {
        RefMut::map(self.0.borrow_mut(), |inner| {
          &mut inner.child_focus_order
        })
      }
    }
  };
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::models::{Monitor, NonTilingWindow, TilingWindow, Workspace};

  #[test]
  fn child_focus_order_yields_all_children_and_terminates() {
    let w1 = TilingWindow::mock().title("w1".to_string()).call();
    let f1 = NonTilingWindow::mock().title("f1".to_string()).call();
    let ws = Workspace::mock()
      .tiling_containers(vec![w1.clone().into()])
      .non_tiling_windows(vec![f1.clone()])
      .call();
    let _monitor = Monitor::mock().workspaces(vec![ws.clone()]).call();

    // Put non-tiling window first in focus order and ensure iterator
    // advances to `w1` without looping infinitely.
    {
      let mut order = ws.borrow_child_focus_order_mut();
      order.clear();
      order.push_back(f1.id());
      order.push_back(w1.id());
    }

    let ids: Vec<Uuid> = ws.child_focus_order().map(|c| c.id()).collect();
    assert_eq!(ids, vec![f1.id(), w1.id()]);

    // Zero-alloc helpers must match iterator semantics identically.
    assert_eq!(
      ws.first_focused_descendant().map(|c| c.id()),
      Some(f1.id())
    );
    assert_eq!(
      ws.find_descendant_by_id(w1.id()).map(|c| c.id()),
      Some(w1.id())
    );
    assert!(!ws.has_multiple_tiling_windows());
  }

  #[test]
  fn first_focused_descendant_skipping_returns_workspace_for_sole_hidden_scratchpad(
  ) {
    let scratch = NonTilingWindow::mock().title("term".to_string()).call();
    let ws = Workspace::mock()
      .non_tiling_windows(vec![scratch.clone()])
      .call();
    let monitor = Monitor::mock().workspaces(vec![ws.clone()]).call();

    let hidden_id = scratch.id();
    let focused =
      monitor.first_focused_descendant_skipping(&|c| c.id() == hidden_id);

    // Must resolve to the workspace itself — NOT the hidden scratchpad!
    assert_eq!(focused.map(|c| c.id()), Some(ws.id()));
  }

  #[test]
  fn first_focused_descendant_skipping_skips_hidden_scratchpad_to_visible_sibling(
  ) {
    let visible = TilingWindow::mock().title("editor".to_string()).call();
    let scratch = NonTilingWindow::mock().title("term".to_string()).call();
    let ws = Workspace::mock()
      .tiling_containers(vec![visible.clone().into()])
      .non_tiling_windows(vec![scratch.clone()])
      .call();
    let monitor = Monitor::mock().workspaces(vec![ws.clone()]).call();

    // Put the hidden scratchpad first in focus order.
    {
      let mut order = ws.borrow_child_focus_order_mut();
      order.clear();
      order.push_back(scratch.id());
      order.push_back(visible.id());
    }

    let hidden_id = scratch.id();
    let focused =
      monitor.first_focused_descendant_skipping(&|c| c.id() == hidden_id);
    assert_eq!(focused.map(|c| c.id()), Some(visible.id()));
  }

  #[test]
  fn first_focused_descendant_skipping_returns_workspace_for_sole_minimized_window(
  ) {
    use crate::traits::WindowGetters;

    let min_win = NonTilingWindow::mock()
      .state(wm_common::WindowState::Minimized)
      .call();
    let ws = Workspace::mock().non_tiling_windows(vec![min_win]).call();
    let monitor = Monitor::mock().workspaces(vec![ws.clone()]).call();

    let focused = monitor.first_focused_descendant_skipping(&|c| {
      c.as_window_container()
        .is_ok_and(|w| w.state() == wm_common::WindowState::Minimized)
    });
    assert_eq!(focused.map(|c| c.id()), Some(ws.id()));
  }

  #[test]
  fn first_focused_descendant_skipping_descends_into_nested_splits() {
    use crate::models::{RootContainer, SplitContainer};

    let w1 = TilingWindow::mock().call();
    let w2 = TilingWindow::mock().call();
    let split = SplitContainer::mock()
      .tiling_containers(vec![w1.clone().into(), w2.clone().into()])
      .call();
    let ws = Workspace::mock()
      .tiling_containers(vec![split.into()])
      .call();
    let monitor = Monitor::mock().workspaces(vec![ws]).call();
    let root = RootContainer::new();
    crate::commands::container::attach_container(
      &monitor.into(),
      &root.clone().into(),
      None,
    )
    .unwrap();

    // Skipping `w1` cleanly resolves to sibling `w2` inside the split.
    let skip_id = w1.id();
    let focused =
      root.first_focused_descendant_skipping(&|c| c.id() == skip_id);
    assert_eq!(focused.map(|c| c.id()), Some(w2.id()));
  }
}

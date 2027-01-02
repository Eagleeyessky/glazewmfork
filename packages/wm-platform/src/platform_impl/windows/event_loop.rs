use std::{
  cell::RefCell,
  collections::{HashMap, VecDeque},
  rc::Rc,
  sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
  },
  thread::{self, ThreadId},
};

use windows::{
  core::w,
  Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    System::Threading::GetCurrentThreadId,
    UI::WindowsAndMessaging::{
      CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
      GetMessageW, PeekMessageW, PostMessageW, PostThreadMessageW,
      RegisterClassW, SendMessageW, TranslateMessage, CS_HREDRAW,
      CS_VREDRAW, CW_USEDEFAULT, MSG, PM_REMOVE, WINDOW_EX_STYLE, WM_APP,
      WM_QUIT, WNDCLASSW, WNDPROC, WS_OVERLAPPEDWINDOW,
    },
  },
};

use crate::{DispatchFn, Dispatcher, WndProcCallback};

/// Private message ID for draining async dispatch closures.
const WM_DISPATCH_ASYNC: u32 = WM_APP + 1;

/// Private message ID for draining a synchronous dispatch closure.
const WM_DISPATCH_SYNC: u32 = WM_APP + 2;

/// Shared queue of asynchronous dispatch closures keyed by monotonic task
/// ID.
type AsyncQueue = Arc<Mutex<VecDeque<(usize, Box<DispatchFn>)>>>;

/// Shared map of synchronous dispatch closure pointers keyed by opaque
/// tokens.
type SyncSlots = Arc<Mutex<HashMap<usize, usize>>>;

thread_local! {
  /// Thread-local handle to the async dispatch queue for `window_proc`.
  static ASYNC_QUEUE: RefCell<Option<AsyncQueue>> =
    const { RefCell::new(None) };

  /// Thread-local handle to the sync dispatch pointer map for `window_proc`.
  ///
  /// Keyed by an opaque monotonic token passed via `WPARAM` so external
  /// processes cannot trigger arbitrary pointer dereferences, and concurrent
  /// `SendMessageW` calls always execute their own exact closure.
  static SYNC_SLOTS: RefCell<Option<SyncSlots>> =
    const { RefCell::new(None) };

  /// Registered callbacks that pre-process messages in the event loop's
  /// window procedure.
  ///
  /// Keyed by a unique callback ID for later deregistration.
  static WNDPROC_CALLBACKS: RefCell<HashMap<usize, Rc<WndProcCallback>>> =
    RefCell::new(HashMap::new());
}

/// Source for dispatching callbacks onto the event loop thread.
#[derive(Clone)]
pub(crate) struct EventLoopSource {
  pub(crate) message_window_handle: isize,
  pub(crate) thread_id: ThreadId,
  os_thread_id: u32,
  next_callback_id: Arc<AtomicUsize>,
  next_sync_token: Arc<AtomicUsize>,
  async_queue: AsyncQueue,
  sync_slots: SyncSlots,
}

impl EventLoopSource {
  pub(crate) fn send_dispatch_async<F>(
    &self,
    dispatch_fn: F,
  ) -> crate::Result<()>
  where
    F: FnOnce() + Send + 'static,
  {
    let task_id = self.next_sync_token.fetch_add(1, Ordering::Relaxed);
    {
      let mut queue = self
        .async_queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      queue.push_back((task_id, Box::new(dispatch_fn)));
    }

    let post_res = unsafe {
      PostMessageW(
        HWND(self.message_window_handle),
        WM_DISPATCH_ASYNC,
        WPARAM(0),
        LPARAM(0),
      )
    };

    if post_res.is_ok() {
      Ok(())
    } else {
      // Remove only our exact queued closure if posting fails so
      // concurrent callers' closures are never dropped.
      let mut queue = self
        .async_queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      if let Some(pos) = queue.iter().position(|(id, _)| *id == task_id) {
        let _ = queue.remove(pos);
      }
      Err(crate::Error::WindowMessage(
        "Failed to post message".to_string(),
      ))
    }
  }

  #[allow(clippy::unnecessary_wraps)]
  pub(crate) fn send_dispatch_sync<F>(
    &self,
    dispatch_fn: F,
  ) -> crate::Result<()>
  where
    F: FnOnce() + Send,
  {
    let dispatch_fn: Box<Box<dyn FnOnce() + Send>> =
      Box::new(Box::new(dispatch_fn));
    let callback_ptr = Box::into_raw(dispatch_fn) as usize;
    let token = self.next_sync_token.fetch_add(1, Ordering::Relaxed);

    {
      let mut slots = self
        .sync_slots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      slots.insert(token, callback_ptr);
    }

    // `SendMessageW` blocks the calling thread until the window procedure
    // processes the message and executes the closure. This guarantees the
    // closure's lifetime remains valid.
    unsafe {
      SendMessageW(
        HWND(self.message_window_handle),
        WM_DISPATCH_SYNC,
        WPARAM(token),
        LPARAM(0),
      );
    }

    // If `SendMessageW` failed (e.g. message window already destroyed),
    // reclaim our own closure so it does not leak.
    let reclaimed = self
      .sync_slots
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .remove(&token);

    if let Some(ptr) = reclaimed {
      // SAFETY: `ptr` was created with `Box::into_raw` above and was not
      // consumed by `window_proc`.
      let _ =
        unsafe { Box::from_raw(ptr as *mut Box<dyn FnOnce() + Send>) };
    }

    Ok(())
  }

  pub(crate) fn send_stop(&self) -> crate::Result<()> {
    unsafe {
      PostThreadMessageW(self.os_thread_id, WM_QUIT, WPARAM(0), LPARAM(0))
    }
    .map_err(|_| {
      crate::Error::WindowMessage(
        "Failed to post quit message".to_string(),
      )
    })
  }

  pub(crate) fn register_wndproc_callback(
    &self,
    callback: Box<WndProcCallback>,
  ) -> crate::Result<usize> {
    let id = self.next_callback_id.fetch_add(1, Ordering::Relaxed);

    // The callback is installed asynchronously on the event loop thread,
    // where it is wrapped in `Rc` for re-entrancy-safe iteration.
    self.send_dispatch_async(move || {
      let callback: Rc<WndProcCallback> = Rc::from(callback);
      WNDPROC_CALLBACKS.with(|cbs| {
        cbs.borrow_mut().insert(id, callback);
      });
    })?;

    Ok(id)
  }

  pub(crate) fn deregister_wndproc_callback(
    &self,
    id: usize,
  ) -> crate::Result<()> {
    self.send_dispatch_async(move || {
      WNDPROC_CALLBACKS.with(|cbs| {
        cbs.borrow_mut().remove(&id);
      });
    })
  }
}

/// Platform-specific implementation of [`EventLoop`].
pub(crate) struct EventLoop {
  source: EventLoopSource,
  stopped: Arc<AtomicBool>,
  window_destroyed: AtomicBool,
}

impl EventLoop {
  /// Implements [`EventLoop::new`].
  pub(crate) fn new() -> crate::Result<(Self, Dispatcher)> {
    // Drain any stale `WM_QUIT` messages left on this thread by a previous
    // event loop instance.
    let mut msg = MSG::default();
    while unsafe {
      PeekMessageW(&raw mut msg, None, WM_QUIT, WM_QUIT, PM_REMOVE)
    }
    .as_bool()
    {}

    let async_queue = Arc::new(Mutex::new(VecDeque::new()));
    let sync_slots = Arc::new(Mutex::new(HashMap::new()));

    ASYNC_QUEUE.with(|slot| {
      *slot.borrow_mut() = Some(Arc::clone(&async_queue));
    });
    SYNC_SLOTS.with(|slot| {
      *slot.borrow_mut() = Some(Arc::clone(&sync_slots));
    });

    // Create a hidden message window on the current thread.
    let window_handle =
      Self::create_message_window(Some(Self::window_proc))?;

    let source = EventLoopSource {
      message_window_handle: window_handle,
      thread_id: thread::current().id(),
      os_thread_id: unsafe { GetCurrentThreadId() },
      next_callback_id: Arc::new(AtomicUsize::new(0)),
      next_sync_token: Arc::new(AtomicUsize::new(1)),
      async_queue,
      sync_slots,
    };

    let stopped = Arc::new(AtomicBool::new(false));
    let dispatcher =
      Dispatcher::new(Some(source.clone()), stopped.clone());

    Ok((
      Self {
        source,
        stopped,
        window_destroyed: AtomicBool::new(false),
      },
      dispatcher,
    ))
  }

  /// Implements [`EventLoop::run`].
  pub(crate) fn run(&self) -> crate::Result<()> {
    tracing::info!("Starting event loop.");
    let mut msg = MSG::default();

    // Start the message loop. Blocks until `WM_QUIT` (`0`) or error
    // (`-1`).
    loop {
      let res = unsafe { GetMessageW(&raw mut msg, None, 0, 0) };
      if res.0 > 0 {
        unsafe {
          TranslateMessage(&raw const msg);
          DispatchMessageW(&raw const msg);
        }
      } else {
        if res.0 == -1 {
          tracing::error!("GetMessageW returned an error; exiting loop.");
        }
        break;
      }
    }

    tracing::info!("Event loop thread exiting.");
    self.stopped.store(true, Ordering::SeqCst);
    if !self.window_destroyed.swap(true, Ordering::SeqCst) {
      unsafe { DestroyWindow(HWND(self.source.message_window_handle)) }?;
    }

    // Drain any remaining queued closures and callbacks on exit.
    self
      .source
      .async_queue
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .clear();
    WNDPROC_CALLBACKS.with(|cbs| cbs.borrow_mut().clear());
    ASYNC_QUEUE.with(|slot| *slot.borrow_mut() = None);
    SYNC_SLOTS.with(|slot| *slot.borrow_mut() = None);

    Ok(())
  }

  /// Shuts down the event loop gracefully.
  pub(crate) fn shutdown(&mut self) -> crate::Result<()> {
    if !self.stopped.swap(true, Ordering::SeqCst) {
      tracing::info!("Shutting down event loop.");
      self.source.send_stop()?;
    }

    if !self.window_destroyed.swap(true, Ordering::SeqCst) {
      let _ =
        unsafe { DestroyWindow(HWND(self.source.message_window_handle)) };
    }

    Ok(())
  }

  /// Creates a hidden message window.
  ///
  /// Returns a handle to the created window.
  fn create_message_window(
    window_procedure: WNDPROC,
  ) -> crate::Result<isize> {
    let wnd_class = WNDCLASSW {
      lpszClassName: w!("MessageWindow"),
      style: CS_HREDRAW | CS_VREDRAW,
      lpfnWndProc: window_procedure,
      ..Default::default()
    };

    unsafe { RegisterClassW(&raw const wnd_class) };

    let handle = unsafe {
      CreateWindowExW(
        WINDOW_EX_STYLE::default(),
        w!("MessageWindow"),
        w!("MessageWindow"),
        WS_OVERLAPPEDWINDOW,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        None,
        None,
        wnd_class.hInstance,
        None,
      )
    };

    if handle.0 == 0 {
      return Err(crate::Error::Platform(
        "Creation of message window failed.".to_string(),
      ));
    }

    Ok(handle.0)
  }

  /// Window procedure for handling messages.
  unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
  ) -> LRESULT {
    if msg == WM_DISPATCH_ASYNC {
      let maybe_fn = ASYNC_QUEUE.with(|slot| {
        slot.borrow().as_ref().and_then(|queue| {
          queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
            .map(|(_, dispatch_fn)| dispatch_fn)
        })
      });
      if let Some(dispatch_fn) = maybe_fn {
        dispatch_fn();
      }
      return LRESULT(0);
    }

    if msg == WM_DISPATCH_SYNC {
      let token = wparam.0;
      let maybe_ptr = SYNC_SLOTS.with(|slot| {
        slot.borrow().as_ref().and_then(|slots| {
          slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&token)
        })
      });
      if let Some(ptr) = maybe_ptr {
        // SAFETY: `ptr` was inserted under `token` by `send_dispatch_sync`
        // using `Box::into_raw` while its caller is blocked in
        // `SendMessageW`.
        let dispatch_fn: Box<Box<dyn FnOnce() + Send>> =
          Box::from_raw(ptr as *mut _);
        dispatch_fn();
      }
      return LRESULT(0);
    }

    // Clone callback handles before invoking to avoid `RefCell` borrow
    // conflicts if a callback re-entrantly registers or deregisters.
    let callbacks: Vec<Rc<WndProcCallback>> = WNDPROC_CALLBACKS
      .with(|cbs| cbs.borrow().values().cloned().collect());

    for callback in callbacks {
      if let Some(result) = callback(hwnd.0, msg, wparam.0, lparam.0) {
        return LRESULT(result);
      }
    }

    // `WM_QUIT` is handled by the message loop and should be forwarded
    // along with other messages.
    DefWindowProcW(hwnd, msg, wparam, lparam)
  }
}

impl Drop for EventLoop {
  fn drop(&mut self) {
    if let Err(err) = self.shutdown() {
      tracing::warn!("Failed to shut down event loop: {err}");
    }
  }
}

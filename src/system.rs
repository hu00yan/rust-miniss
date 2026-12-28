//! Internal environment interfaces between production code and the
//! deterministic simulator.
//!
//! Production modules depend on these small interfaces, never on `crate::sim`
//! directly. The simulator implements them and installs its implementation for
//! the lifetime of a [`crate::sim::Simulator`] via the RAII guards below; when
//! no simulator is active the thread-local slots are empty and production takes
//! its normal host path.
//!
//! Two boundaries live here:
//!
//! * [`net::SocketSystem`] — the socket-construction/query/release seam used by
//!   `src/net.rs`: binding listeners and UDP sockets, creating the unconnected
//!   stream endpoint for `connect`, querying `local_addr`, releasing a
//!   descriptor on drop, and telling the wrappers to skip their direct host
//!   syscall fast paths. The host path (socket2/libc/mio) stays in `net.rs`;
//!   the simulator supplies placeholder descriptors backed by its network
//!   world.
//! * [`task_panic`] — the notification hook called by production `CpuCore`
//!   panic-isolation arms so a simulated run can report a swallowed task panic
//!   as [`crate::sim::SimFailure::TaskPanic`].
//!
//! The runtime's I/O backend boundary (`IoProvider`/`EventLoopDriver`, with
//! `Op`/`CompletionKind`) and the timer clock seam (`crate::clock`) are the
//! other two interfaces; together these are the complete production surface the
//! simulator attaches to.

pub(crate) mod net {
    use std::cell::RefCell;
    use std::io;
    use std::net::SocketAddr;
    use std::os::fd::OwnedFd;
    use std::os::unix::io::RawFd;
    use std::rc::Rc;

    /// Socket operations the network wrappers delegate to when a simulated
    /// system is installed. Each method mirrors one production wrapper
    /// operation; the host implementation remains inside `src/net.rs`.
    pub(crate) trait SocketSystem {
        /// Synchronously binds a TCP listener and returns its descriptor.
        fn bind_listener(
            &self,
            addr: SocketAddr,
            backlog: i32,
            reuse_port: bool,
        ) -> io::Result<OwnedFd>;

        /// Synchronously binds a UDP socket and returns its descriptor.
        fn bind_udp(&self, addr: SocketAddr, reuse_port: bool) -> io::Result<OwnedFd>;

        /// Creates an unconnected TCP stream endpoint descriptor for
        /// `AsyncTcpStream::connect`; the following `Op::Connect` links it.
        fn connect_socket(&self) -> io::Result<OwnedFd>;

        /// Queries the bound local address of a listener, stream or UDP socket.
        fn local_addr(&self, fd: RawFd) -> io::Result<SocketAddr>;

        /// Releases a socket endpoint when its production wrapper drops.
        fn release_fd(&self, fd: RawFd);
    }

    thread_local! {
        /// Active socket system for this thread, if any (installed only while a
        /// simulator world is active). Empty outside simulation.
        static ACTIVE_SOCKET_SYSTEM: RefCell<Option<Rc<dyn SocketSystem>>> =
            const { RefCell::new(None) };
    }

    /// RAII installation of a socket system; restores the previous one on drop
    /// (nesting safe).
    pub(crate) struct SocketSystemGuard {
        previous: Option<Rc<dyn SocketSystem>>,
    }

    impl Drop for SocketSystemGuard {
        fn drop(&mut self) {
            ACTIVE_SOCKET_SYSTEM.with(|slot| *slot.borrow_mut() = self.previous.take());
        }
    }

    /// Installs `system` as this thread's socket system until the guard drops.
    pub(crate) fn install(system: Rc<dyn SocketSystem>) -> SocketSystemGuard {
        let previous = ACTIVE_SOCKET_SYSTEM.with(|slot| slot.borrow_mut().replace(system));
        SocketSystemGuard { previous }
    }

    /// Returns the installed socket system, if any.
    #[inline]
    pub(crate) fn active() -> Option<Rc<dyn SocketSystem>> {
        ACTIVE_SOCKET_SYSTEM.with(|slot| slot.borrow().clone())
    }

    /// Whether socket wrappers should skip their host syscall paths on this
    /// thread.
    #[inline]
    pub(crate) fn is_simulated() -> bool {
        ACTIVE_SOCKET_SYSTEM.with(|slot| slot.borrow().is_some())
    }

    /// Releases `fd` through the installed socket system, if any.
    #[inline]
    pub(crate) fn release_fd(fd: RawFd) {
        if let Some(system) = active() {
            system.release_fd(fd);
        }
    }
}

pub(crate) mod task_panic {
    use std::cell::RefCell;
    use std::rc::Rc;

    /// Observer invoked when production `CpuCore` catches a task/recipe panic.
    pub(crate) type TaskPanicHook = Rc<dyn Fn()>;

    thread_local! {
        /// Active panic observer for this thread, if any (installed only while
        /// a simulator world is active).
        static TASK_PANIC_HOOK: RefCell<Option<TaskPanicHook>> = const { RefCell::new(None) };
    }

    /// RAII installation of a panic observer; restores the previous one on drop
    /// (nesting safe).
    pub(crate) struct TaskPanicHookGuard {
        previous: Option<TaskPanicHook>,
    }

    impl Drop for TaskPanicHookGuard {
        fn drop(&mut self) {
            TASK_PANIC_HOOK.with(|slot| *slot.borrow_mut() = self.previous.take());
        }
    }

    /// Installs `hook` as this thread's task-panic observer until the guard
    /// drops.
    pub(crate) fn install(hook: TaskPanicHook) -> TaskPanicHookGuard {
        let previous = TASK_PANIC_HOOK.with(|slot| slot.borrow_mut().replace(hook));
        TaskPanicHookGuard { previous }
    }

    /// Called from production panic-isolation arms. No-op outside a simulated
    /// run (the common production case): the thread-local slot is empty.
    #[inline]
    pub(crate) fn note_task_panic() {
        let active = TASK_PANIC_HOOK.with(|slot| slot.borrow().clone());
        if let Some(hook) = active {
            hook();
        }
    }
}

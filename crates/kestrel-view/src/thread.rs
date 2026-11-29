//! A PipeWire main loop on its own thread, as in `kestrel-audio`.

use std::rc::Rc;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use pipewire as pw;
use pw::core::CoreRc;
use pw::main_loop::MainLoopRc;

use crate::Error;

enum Message {
    Wake,
    Quit,
}

/// Runs a PipeWire main loop until dropped.
pub(crate) struct LoopThread {
    thread: Option<JoinHandle<()>>,
    messages: pw::channel::Sender<Message>,
}

impl std::fmt::Debug for LoopThread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoopThread").finish_non_exhaustive()
    }
}

impl LoopThread {
    /// Starts a thread named `name` that connects to PipeWire, builds what
    /// it holds with `build` and runs the loop. [`wake`](Self::wake) calls
    /// `on_wake` with it on the loop thread. Returns once `build` returned.
    pub(crate) fn start<H: 'static>(
        name: &str,
        build: impl FnOnce(&MainLoopRc, &CoreRc) -> Result<H, Error> + Send + 'static,
        on_wake: impl Fn(&H) + Send + 'static,
    ) -> Result<Self, Error> {
        let (ready, started) = mpsc::channel();
        let (messages, receiver) = pw::channel::channel();
        let thread = thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let run = || -> Result<_, Error> {
                    pw::init();
                    let main_loop = MainLoopRc::new(None)?;
                    let context = pw::context::ContextRc::new(&main_loop, None)?;
                    let core = context.connect_rc(None)?;
                    let held = build(&main_loop, &core)?;
                    Ok((main_loop, context, core, held))
                };
                match run() {
                    Ok((main_loop, _context, _core, held)) => {
                        let quitting = main_loop.clone();
                        let held = Rc::new(held);
                        let woken = Rc::clone(&held);
                        let _attached =
                            receiver.attach(main_loop.loop_(), move |message| match message {
                                Message::Wake => on_wake(&woken),
                                Message::Quit => quitting.quit(),
                            });
                        let _ = ready.send(Ok(()));
                        main_loop.run();
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error));
                    }
                }
            })
            .map_err(Error::Thread)?;
        match started.recv() {
            Ok(Ok(())) => Ok(Self {
                thread: Some(thread),
                messages,
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                Err(Error::PipeWire("the PipeWire thread stopped".into()))
            }
        }
    }

    /// Calls `on_wake` on the loop thread.
    pub(crate) fn wake(&self) {
        let _ = self.messages.send(Message::Wake);
    }
}

impl Drop for LoopThread {
    fn drop(&mut self) {
        let _ = self.messages.send(Message::Quit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

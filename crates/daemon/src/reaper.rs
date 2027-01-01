use std::{
    sync::mpsc::{self, RecvTimeoutError, Sender},
    thread,
    time::Duration,
};

use portable_pty::Child;

pub type PaneChild = Box<dyn Child + Send + Sync>;

#[derive(Clone)]
pub struct Reaper(Sender<PaneChild>);

impl Reaper {
    pub fn start() -> std::io::Result<Self> {
        let (send, receive) = mpsc::channel::<PaneChild>();
        thread::Builder::new()
            .name("rimuru-reaper".into())
            .spawn(move || {
                let mut pending = Vec::new();
                loop {
                    match receive.recv_timeout(Duration::from_millis(50)) {
                        Ok(child) => pending.push(child),
                        Err(RecvTimeoutError::Timeout) if pending.is_empty() => {
                            match receive.recv() {
                                Ok(child) => pending.push(child),
                                Err(_) => break,
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                    pending.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
                }
            })?;
        Ok(Self(send))
    }

    pub fn reap(&self, child: PaneChild) {
        let _ = self.0.send(child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use portable_pty::{ChildKiller, ExitStatus};
    use std::io;

    #[derive(Debug)]
    struct TestChild {
        exits: bool,
        checked: Sender<()>,
    }

    impl Child for TestChild {
        fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            let _ = self.checked.send(());
            Ok(self.exits.then(|| ExitStatus::with_exit_code(0)))
        }

        fn wait(&mut self) -> io::Result<ExitStatus> {
            panic!("the reaper must never block on a child");
        }

        fn process_id(&self) -> Option<u32> {
            None
        }
    }

    impl ChildKiller for TestChild {
        fn kill(&mut self) -> io::Result<()> {
            unreachable!("the pane has already signaled the child");
        }

        fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
            unreachable!("the reaper does not signal children");
        }
    }

    #[test]
    fn a_stalled_child_does_not_block_reaping_other_children() -> anyhow::Result<()> {
        let reaper = Reaper::start()?;
        let (checked, stalled) = mpsc::channel();
        reaper.reap(Box::new(TestChild {
            exits: false,
            checked,
        }));
        stalled.recv_timeout(Duration::from_secs(1))?;

        let (checked, exited) = mpsc::channel();
        reaper.reap(Box::new(TestChild {
            exits: true,
            checked,
        }));
        exited.recv_timeout(Duration::from_secs(1))?;
        assert!(exited.recv_timeout(Duration::from_secs(1)).is_err());
        Ok(())
    }
}

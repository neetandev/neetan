//! Bounded message queue between two threads that allocates only at its creation.

use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

/// Waiting messages in their order of arrival.
struct Slots<Message> {
    messages: Box<[Option<Message>]>,
    /// Position of the oldest message in `messages`.
    first: usize,
    /// Number of waiting messages.
    length: usize,
    /// One side of the mailbox is dropped.
    closed: bool,
}

impl<Message> Slots<Message> {
    /// Most messages that wait in the mailbox.
    fn capacity(&self) -> usize {
        self.messages.len()
    }
}

/// The state that both sides of a mailbox share.
struct Shared<Message> {
    slots: Mutex<Slots<Message>>,
    /// Signals a new message, a free slot and the drop of one side.
    changed: Condvar,
}

impl<Message> Shared<Message> {
    /// Locks the slots. A panic of the other thread leaves the slots in a consistent state.
    fn lock(&self) -> MutexGuard<'_, Slots<Message>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Marks the mailbox as closed and wakes the other side.
    fn close(&self) {
        self.lock().closed = true;
        self.changed.notify_all();
    }
}

/// Sending side of a mailbox.
pub struct MailboxSender<Message>(Arc<Shared<Message>>);

/// Receiving side of a mailbox.
pub struct MailboxReceiver<Message>(Arc<Shared<Message>>);

/// The other side of the mailbox is dropped.
#[derive(Debug, PartialEq, Eq)]
pub struct Disconnected;

/// Failure of a receive with a time limit.
#[derive(Debug, PartialEq, Eq)]
pub enum ReceiveTimeoutError {
    /// No message arrived in time.
    Timeout,
    /// The sending side is dropped and no message waits.
    Disconnected,
}

/// Creates an empty mailbox for at most `capacity` waiting messages and returns its two sides.
///
/// Panics when `capacity` is zero.
pub fn mailbox<Message>(capacity: usize) -> (MailboxSender<Message>, MailboxReceiver<Message>) {
    assert!(capacity > 0, "a mailbox holds at least one message");
    let shared = Arc::new(Shared {
        slots: Mutex::new(Slots {
            messages: (0..capacity).map(|_| None).collect(),
            first: 0,
            length: 0,
            closed: false,
        }),
        changed: Condvar::new(),
    });
    (MailboxSender(Arc::clone(&shared)), MailboxReceiver(shared))
}

impl<Message> MailboxSender<Message> {
    /// Adds `message` to the mailbox and waits for a free slot when the mailbox is full.
    pub fn send(&self, message: Message) -> Result<(), Disconnected> {
        let shared = &*self.0;
        let mut slots = shared
            .changed
            .wait_while(shared.lock(), |slots| {
                !slots.closed && slots.length == slots.capacity()
            })
            .unwrap_or_else(PoisonError::into_inner);
        if slots.closed {
            return Err(Disconnected);
        }
        let position = (slots.first + slots.length) % slots.capacity();
        slots.messages[position] = Some(message);
        slots.length += 1;
        drop(slots);
        shared.changed.notify_all();
        Ok(())
    }
}

impl<Message> MailboxReceiver<Message> {
    /// Waits for the oldest message and takes it.
    pub fn receive(&self) -> Result<Message, Disconnected> {
        let shared = &*self.0;
        let slots = shared
            .changed
            .wait_while(shared.lock(), |slots| !slots.closed && slots.length == 0)
            .unwrap_or_else(PoisonError::into_inner);
        take_oldest(shared, slots).ok_or(Disconnected)
    }

    /// Waits at most `timeout` for the oldest message and takes it.
    pub fn receive_timeout(&self, timeout: Duration) -> Result<Message, ReceiveTimeoutError> {
        let shared = &*self.0;
        let (slots, _) = shared
            .changed
            .wait_timeout_while(shared.lock(), timeout, |slots| {
                !slots.closed && slots.length == 0
            })
            .unwrap_or_else(PoisonError::into_inner);
        let closed = slots.closed;
        take_oldest(shared, slots).ok_or(if closed {
            ReceiveTimeoutError::Disconnected
        } else {
            ReceiveTimeoutError::Timeout
        })
    }
}

/// Takes the oldest message of `slots` and wakes a waiting sender.
fn take_oldest<Message>(
    shared: &Shared<Message>,
    mut slots: MutexGuard<'_, Slots<Message>>,
) -> Option<Message> {
    if slots.length == 0 {
        return None;
    }
    let first = slots.first;
    let message = slots.messages[first].take();
    slots.first = (first + 1) % slots.capacity();
    slots.length -= 1;
    drop(slots);
    shared.changed.notify_all();
    message
}

impl<Message> Drop for MailboxSender<Message> {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl<Message> Drop for MailboxReceiver<Message> {
    fn drop(&mut self) {
        self.0.close();
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use test_support::allocation::count_allocations;

    use super::*;

    #[test]
    fn messages_arrive_in_order() {
        let (sender, receiver) = mailbox(2);
        sender.send(1).unwrap();
        sender.send(2).unwrap();
        assert_eq!(receiver.receive(), Ok(1));
        sender.send(3).unwrap();
        assert_eq!(receiver.receive(), Ok(2));
        assert_eq!(receiver.receive(), Ok(3));
    }

    #[test]
    fn capacity_bounds_the_waiting_messages() {
        let (sender, receiver) = mailbox(3);
        let producer = thread::spawn(move || {
            for value in 0..4 {
                sender.send(value).unwrap();
            }
        });
        while !producer.is_finished() && receiver.0.lock().length < 3 {
            thread::yield_now();
        }
        assert_eq!(receiver.0.lock().length, 3);
        assert!(!producer.is_finished());
        assert_eq!(receiver.receive(), Ok(0));
        producer.join().unwrap();
        assert_eq!(receiver.receive(), Ok(1));
        assert_eq!(receiver.receive(), Ok(2));
        assert_eq!(receiver.receive(), Ok(3));
        assert_eq!(receiver.receive(), Err(Disconnected));
    }

    #[test]
    #[should_panic(expected = "a mailbox holds at least one message")]
    fn zero_capacity_is_rejected() {
        let _ = mailbox::<u32>(0);
    }

    #[test]
    fn receive_times_out_without_message() {
        let (_sender, receiver) = mailbox::<u32>(1);
        assert_eq!(
            receiver.receive_timeout(Duration::from_millis(1)),
            Err(ReceiveTimeoutError::Timeout)
        );
    }

    #[test]
    fn dropped_sender_disconnects_after_the_waiting_messages() {
        let (sender, receiver) = mailbox(2);
        sender.send(7).unwrap();
        drop(sender);
        assert_eq!(receiver.receive_timeout(Duration::from_secs(5)), Ok(7));
        assert_eq!(
            receiver.receive_timeout(Duration::from_secs(5)),
            Err(ReceiveTimeoutError::Disconnected)
        );
        assert_eq!(receiver.receive(), Err(Disconnected));
    }

    #[test]
    fn dropped_receiver_disconnects_the_sender() {
        let (sender, receiver) = mailbox(2);
        drop(receiver);
        assert_eq!(sender.send(1), Err(Disconnected));
    }

    #[test]
    fn full_mailbox_waits_for_the_receiver() {
        let (sender, receiver) = mailbox(2);
        let consumer = thread::spawn(move || {
            (0..100)
                .map(|_| receiver.receive().unwrap())
                .collect::<Vec<u32>>()
        });
        for value in 0..100 {
            sender.send(value).unwrap();
        }
        assert_eq!(consumer.join().unwrap(), (0..100).collect::<Vec<u32>>());
    }

    #[test]
    fn round_trips_make_no_allocation() {
        let (request_sender, request_receiver) = mailbox::<Vec<u8>>(2);
        let (response_sender, response_receiver) = mailbox(2);
        let echo = thread::spawn(move || {
            count_allocations(|| {
                while let Ok(buffer) = request_receiver.receive() {
                    if response_sender.send(buffer).is_err() {
                        break;
                    }
                }
            })
            .0
        });
        let mut buffer = Vec::with_capacity(16);
        let (allocations, ()) = count_allocations(|| {
            for value in 0..1_000u16 {
                buffer.clear();
                buffer.extend_from_slice(&value.to_le_bytes());
                request_sender.send(buffer).unwrap();
                buffer = response_receiver
                    .receive_timeout(Duration::from_secs(5))
                    .unwrap();
                assert_eq!(buffer, value.to_le_bytes());
            }
        });
        drop(request_sender);
        assert_eq!(allocations, 0, "main thread");
        assert_eq!(echo.join().unwrap(), 0, "echo thread");
    }
}

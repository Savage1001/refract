use std::{
    collections::VecDeque,
    io::{self, Read},
};

pub(crate) struct CapturedOutput {
    pub(crate) bytes: Vec<u8>,
    pub(crate) truncated: bool,
}

impl CapturedOutput {
    /// Drain the entire pipe so the child can exit. Only the last bytes
    /// are retained for diagnostics. Queries also need to detect truncation.
    pub(crate) fn read(mut input: impl Read, limit: usize) -> io::Result<Self> {
        let mut buffer = [0; 8192];
        let mut tail = VecDeque::new();
        let mut truncated = false;
        loop {
            let count = match input.read(&mut buffer) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if count == 0 {
                return Ok(Self {
                    bytes: tail.into(),
                    truncated,
                });
            }
            let discard = (tail.len() + count).saturating_sub(limit);
            truncated |= discard > 0;
            tail.drain(..discard.min(tail.len()));
            tail.extend(&buffer[count.saturating_sub(limit)..count]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_an_interrupted_read() {
        struct InterruptedOnce(Option<&'static [u8]>);

        impl Read for InterruptedOnce {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                match &mut self.0 {
                    Some(bytes) => bytes.read(buffer),
                    None => {
                        self.0 = Some(b"done");
                        Err(io::ErrorKind::Interrupted.into())
                    }
                }
            }
        }

        let output = CapturedOutput::read(InterruptedOnce(None), 4).unwrap();
        assert_eq!(output.bytes, b"done");
        assert!(!output.truncated);
    }

    #[test]
    fn drains_the_pipe_and_reports_only_actual_truncation() {
        let mut bytes = vec![b'x'; 20_000];
        bytes.extend_from_slice(b"final error");
        for limit in [0, 11, 10_000, bytes.len(), bytes.len() + 1] {
            let mut input = bytes.as_slice();
            let output = CapturedOutput::read(&mut input, limit).unwrap();
            assert!(input.is_empty());
            assert_eq!(output.bytes, bytes[bytes.len().saturating_sub(limit)..]);
            assert_eq!(output.truncated, limit < bytes.len());
        }
    }
}

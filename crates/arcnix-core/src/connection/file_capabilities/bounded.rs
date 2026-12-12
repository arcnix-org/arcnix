use std::io::{self, Read};

const CHUNK: usize = 64 * 1024;

/// A canceled consumer can leave one blocking read in progress. Do not
/// schedule another read or publish a partial document once it has gone.
pub(super) fn read(
    mut file: impl Read,
    size: u64,
    limit: usize,
    active: &dyn Fn() -> bool,
) -> io::Result<Vec<u8>> {
    let too_large = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("File exceeds {} MiB", limit / (1024 * 1024)),
        )
    };
    if size > limit as u64 {
        return Err(too_large());
    }
    let mut bytes = Vec::with_capacity(size as usize);
    let mut chunk = [0; CHUNK];
    while active() {
        let count = (limit - bytes.len()).saturating_add(1).min(CHUNK);
        match file.read(&mut chunk[..count]) {
            Ok(0) => return Ok(bytes),
            Ok(n) if n > limit - bytes.len() => return Err(too_large()),
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::Interrupted,
        "File read canceled",
    ))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn pdf_read_stops_between_chunks_and_checks_for_growth() {
        let active = || true;
        let input = vec![7; 2 * CHUNK];
        assert_eq!(
            read(input.as_slice(), input.len() as u64, input.len(), &active).unwrap(),
            input
        );
        let growing = read(input.as_slice(), 3, 4, &active).unwrap_err();
        assert_eq!(growing.kind(), io::ErrorKind::InvalidData);
        let mut untouched = input.as_slice();
        assert!(read(&mut untouched, 5, 4, &active).is_err());
        assert!(read(&mut untouched, 4, 4, &|| false).is_err());
        assert_eq!(untouched.len(), input.len());

        // Model a tab closing while a blocking read is already in flight.
        struct SlowRead<'a> {
            closed: &'a Cell<Option<Instant>>,
            consumed: usize,
        }
        impl Read for SlowRead<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                assert_eq!(self.consumed, 0, "issued another read after cancellation");
                self.closed.set(Some(Instant::now()));
                std::thread::sleep(Duration::from_millis(10));
                self.consumed += buf.len();
                Ok(buf.len())
            }
        }
        let closed = Cell::new(None);
        let mut file = SlowRead {
            closed: &closed,
            consumed: 0,
        };
        let limit = 64 * 1024 * 1024;
        let error = read(&mut file, limit as u64, limit, &|| closed.get().is_none()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(file.consumed, CHUNK);
        eprintln!(
            "PDF cancellation after {:?}, consumed {} bytes, returned no payload",
            closed.get().unwrap().elapsed(),
            file.consumed
        );
    }
}

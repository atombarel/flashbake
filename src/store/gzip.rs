//! gzp schedules fixed-size blocks on arbitrary workers. Reusing the worker's
//! zlib-ng state after reset can change compressed bytes for identical large
//! inputs. Keep the explicit previous-block dictionary, but start a fresh
//! encoder per block so scheduling never affects registry blob identity.
use flate2::Compression;
use gzp::{FormatSpec, GzpError, deflate::Gzip};

#[derive(Clone, Copy, Debug)]
pub(super) struct StableGzip;

impl FormatSpec for StableGzip {
    type C = <Gzip as FormatSpec>::C;
    type Compressor = ();

    fn new() -> Self {
        Self
    }

    fn needs_dict(&self) -> bool {
        Gzip::new().needs_dict()
    }

    fn create_compressor(&self, _: Compression) -> Result<(), GzpError> {
        Ok(())
    }

    fn encode(
        &self,
        input: &[u8],
        _: &mut (),
        level: Compression,
        dict: Option<&bytes::Bytes>,
        last: bool,
    ) -> Result<Vec<u8>, GzpError> {
        let gzip = Gzip::new();
        let mut encoder = gzip.create_compressor(level)?;
        gzip.encode(input, &mut encoder, level, dict, last)
    }

    fn header(&self, level: Compression) -> Vec<u8> {
        Gzip::new().header(level)
    }

    fn footer(&self, check: &Self::C) -> Vec<u8> {
        Gzip::new().footer(check)
    }
}

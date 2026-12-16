//! DNP3 (IEEE 1815) codec for opencap's read-only master and read-only outstation (ADR-0015). No I/O: bytes in,
//! structures out.
//!
//! - [`crc`] is CRC-16/DNP.
//! - [`link`] has the link frames (start `05 64`, 16-byte data blocks each with a CRC) and an incremental decoder.
//! - [`transport`] has the segments and reassembly.
//! - [`app`] has the requests the master may send. [`app::Request`] is closed: READ, CONFIRM and ENABLE_UNSOLICITED,
//!   nothing that writes or operates (ADR-0008).
//! - [`request`] and [`encode`] are the outstation side (the north DNP3 server): [`request`] reads any request a master
//!   sends, so that a write or a control can be recognised and refused; [`encode`] builds responses, IIN, static and
//!   event objects, and the echo of a refused control. Neither acts on a request.
//! - [`response`] reads responses and unsolicited responses: IIN bits and the static and event objects of binary,
//!   double-bit, counter, frozen counter, analog and output-status points, with flags and times.
//!
//! Written from the frame layouts of IEEE 1815 as summarised in `docs/spikes/dnp3.md`. No source of any
//! non-commercial stack was read.

pub mod app;
pub mod crc;
pub mod encode;
pub mod link;
pub mod request;
pub mod response;
pub mod transport;

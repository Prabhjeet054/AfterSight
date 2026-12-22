//! [`AudioOs`] over the real Windows calls.

use std::sync::Arc;
use std::time::Instant;

use aftersight_audio::{AudioError, RingProducer};

use super::{com, endpoints, processes, registry, sessions, stream, windows_list};
use crate::model::{
    AudioOs, Endpoint, MicPrivacy, OpenRequest, ProcessEntry, Session, StreamCounters, TopWindow,
};

/// The real OS. Stateless: every call joins the MTA on the calling thread
/// and asks Windows afresh.
#[derive(Clone, Copy, Debug, Default)]
pub struct WinAudioOs;

/// An open WASAPI stream (its capture thread).
pub struct WinStream(stream::CaptureStream);

impl AudioOs for WinAudioOs {
    type Stream = WinStream;

    fn endpoints(&self) -> Result<Vec<Endpoint>, AudioError> {
        endpoints::capture().map_err(|_| AudioError::Device("the device enumerator failed"))
    }

    fn default_capture(&self) -> Option<String> {
        endpoints::default_capture()
    }

    fn default_render(&self) -> Option<Endpoint> {
        endpoints::default_render()
    }

    fn mic_privacy(&self) -> MicPrivacy {
        registry::mic_privacy()
    }

    fn sessions(&self) -> Vec<Session> {
        com::ensure_mta();
        sessions::sessions()
    }

    fn processes(&self) -> Vec<ProcessEntry> {
        processes::processes()
    }

    fn consent_in_use(&self) -> Vec<String> {
        registry::consent_in_use()
    }

    fn windows(&self) -> (Vec<TopWindow>, Option<u32>) {
        windows_list::windows()
    }

    fn build(&self) -> u32 {
        registry::build()
    }

    fn own_pid(&self) -> u32 {
        std::process::id()
    }

    fn open(
        &self,
        request: &OpenRequest,
        sink: RingProducer,
        counters: Arc<StreamCounters>,
        deadline: Instant,
    ) -> Result<WinStream, AudioError> {
        stream::open(request, sink, counters, deadline).map(WinStream)
    }

    fn close(&self, stream: WinStream) -> Result<(), AudioError> {
        stream::close(stream.0);
        Ok(())
    }
}

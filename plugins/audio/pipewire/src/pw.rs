//! PipeWire real-time output stream thread.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use pipewire as pw;
use pw::loop_::IsSource;
use pw::spa;
use pw::spa::pod::Pod;
use pw::spa::sys as spa_sys;

use crate::out::{CHANNELS, OutError, OutShared, Renderer, StreamState};

pub(crate) const QUANTUM: u32 = 1024;
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const STRIDE: usize = CHANNELS * 4;

#[cfg(test)]
const MAX_SUPPRESS_READY_SLOTS: usize = 8;

#[cfg(test)]
static TEST_SUPPRESS_READY_SLOTS: [std::sync::atomic::AtomicUsize; MAX_SUPPRESS_READY_SLOTS] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; MAX_SUPPRESS_READY_SLOTS];

#[cfg(test)]
pub(crate) struct SuppressReadyGuard {
    shared_key: usize,
}

#[cfg(test)]
impl Drop for SuppressReadyGuard {
    fn drop(&mut self) {
        for slot in &TEST_SUPPRESS_READY_SLOTS {
            let _ = slot.compare_exchange(
                self.shared_key,
                0,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }
}

#[cfg(test)]
pub(crate) fn suppress_ready_once_for(shared: &OutShared) -> SuppressReadyGuard {
    let shared_key = std::ptr::from_ref(shared) as usize;
    loop {
        for slot in &TEST_SUPPRESS_READY_SLOTS {
            if slot
                .compare_exchange(
                    0,
                    shared_key,
                    std::sync::atomic::Ordering::AcqRel,
                    std::sync::atomic::Ordering::Relaxed,
                )
                .is_ok()
            {
                return SuppressReadyGuard { shared_key };
            }
        }
        std::thread::yield_now();
    }
}

#[cfg(test)]
fn take_suppress_ready_for(shared: &OutShared) -> bool {
    let shared_key = std::ptr::from_ref(shared) as usize;
    for slot in &TEST_SUPPRESS_READY_SLOTS {
        if slot
            .compare_exchange(
                shared_key,
                0,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Relaxed,
            )
            .is_ok()
        {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PwStage {
    MainLoop,
    Context,
    Connect,
    CreateStream,
    RegisterListener,
    ConnectStream,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PwCmd {
    Quit,
    Flush,
    SetActive(bool),
}

pub(crate) type ReadyRx = mpsc::Receiver<Result<(), OutError>>;
pub(crate) type SpawnResult = Result<(PwBackend, ReadyRx), (OutError, Option<Renderer>)>;

pub struct PwBackend {
    tx: Option<pw::channel::Sender<PwCmd>>,
    thread: Option<JoinHandle<Option<Renderer>>>,
}

impl PwBackend {
    /// Spawns the PipeWire thread and returns immediately with a readiness receiver (R2-6).
    #[allow(clippy::disallowed_methods)]
    pub fn spawn(stream_name: &str, renderer: Renderer, rate: u32) -> SpawnResult {
        let (tx, rx) = pw::channel::channel::<PwCmd>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), OutError>>(1);
        let owned_name =
            if stream_name.is_empty() { "profluens".to_owned() } else { stream_name.to_owned() };
        let shared = Arc::clone(renderer.shared());
        let backend_gen = shared.begin_backend_gen();

        let handoff = Arc::new(std::sync::Mutex::new(Some(renderer)));
        let thread_handoff = Arc::clone(&handoff);
        let spawned = std::thread::Builder::new().name("pf-pipewire".into()).spawn(move || {
            let moved_renderer =
                thread_handoff.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take()?;
            let slot = RendererSlot(Box::into_raw(Box::new(moved_renderer)));
            let ran = run_loop(&owned_name, slot, rate, backend_gen, rx, &ready_tx);
            // Safe because run_loop disconnects and drops the stream before returning.
            #[allow(unsafe_code)]
            let recovered = *unsafe { Box::from_raw(slot.0) };
            if let Err(err) = ran {
                recovered.shared().set_stream_state_for(backend_gen, StreamState::Failed);
                recovered.shared().set_stream_error_for(backend_gen, Some(err.to_string()));
                let _ = ready_tx.try_send(Err(err));
            } else {
                recovered.shared().set_stream_state_for(backend_gen, StreamState::Disconnected);
            }
            Some(recovered)
        });

        let thread = match spawned {
            Ok(handle) => handle,
            Err(err) => {
                let recovered =
                    handoff.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
                return Err((OutError::ThreadSpawn(err), recovered));
            }
        };
        Ok((Self { tx: Some(tx), thread: Some(thread) }, ready_rx))
    }

    #[cfg(test)]
    pub(crate) fn from_test_channel(tx: pw::channel::Sender<PwCmd>) -> Self {
        Self { tx: Some(tx), thread: None }
    }

    pub fn flush_stream(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(PwCmd::Flush);
        }
    }

    pub fn set_active(&self, active: bool) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(PwCmd::SetActive(active));
        }
    }

    pub fn begin_stop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(PwCmd::Quit);
        }
    }

    pub fn try_finish_stop(&mut self) -> Option<Option<Renderer>> {
        let Some(thread) = self.thread.as_ref() else {
            return Some(None);
        };
        if !thread.is_finished() {
            return None;
        }
        Some(self.thread.take().and_then(|handle| handle.join().ok().flatten()))
    }

    pub fn detach(&mut self) {
        self.tx = None;
        self.thread = None;
    }

    pub fn stop(&mut self) -> Option<Renderer> {
        self.begin_stop();
        self.thread.take().and_then(|thread| thread.join().ok().flatten())
    }
}

impl Drop for PwBackend {
    fn drop(&mut self) {
        drop(self.stop());
    }
}

fn out_delay_ns(time: &pw::sys::pw_time, stream_rate: u32) -> u64 {
    let delay = if time.rate.denom == 0 || time.delay <= 0 {
        0
    } else {
        let ns = time.delay as u128 * u128::from(time.rate.num) * 1_000_000_000
            / u128::from(time.rate.denom);
        u64::try_from(ns).unwrap_or(u64::MAX)
    };
    let frames_ns = |frames: u64| {
        if stream_rate == 0 {
            0
        } else {
            u64::try_from(u128::from(frames) * 1_000_000_000 / u128::from(stream_rate))
                .unwrap_or(u64::MAX)
        }
    };
    delay.saturating_add(frames_ns(time.queued)).saturating_add(frames_ns(time.buffered))
}

fn query_delay_ns(stream: &pw::stream::StreamRef, rate: u32) -> Option<u64> {
    // Safe because pw_time is plain integers and zeroed memory is valid.
    #[allow(unsafe_code)]
    let mut time: pw::sys::pw_time = unsafe { std::mem::zeroed() };
    // Safe because stream is live during the process callback on the data thread.
    #[allow(unsafe_code)]
    let result = unsafe {
        pw::sys::pw_stream_get_time_n(
            stream.as_raw_ptr(),
            &mut time,
            std::mem::size_of::<pw::sys::pw_time>(),
        )
    };
    (result >= 0).then(|| out_delay_ns(&time, rate))
}

#[inline]
#[allow(unsafe_code)]
unsafe fn fill_raw_silence(raw_buf: *mut pw::sys::pw_buffer) {
    let requested = unsafe { (*raw_buf).requested };
    let spa_buf = unsafe { (*raw_buf).buffer };
    if !spa_buf.is_null()
        && unsafe { (*spa_buf).n_datas } > 0
        && !unsafe { (*spa_buf).datas }.is_null()
    {
        let data = unsafe { &mut *(*spa_buf).datas };
        if !data.data.is_null() && !data.chunk.is_null() {
            let max_bytes = data.maxsize as usize;
            let max_frames = max_bytes / STRIDE;
            let want_frames =
                if requested > 0 { (requested as usize).min(max_frames) } else { max_frames };
            let target_bytes = want_frames * STRIDE;
            let slice =
                unsafe { std::slice::from_raw_parts_mut(data.data.cast::<u8>(), target_bytes) };
            slice.fill(0);
            unsafe {
                (*data.chunk).offset = 0;
                (*data.chunk).stride = STRIDE as i32;
                (*data.chunk).size = target_bytes as u32;
                (*raw_buf).size = want_frames as u64;
            }
        }
    }
}

fn fill_stream_silence(stream: &pw::stream::StreamRef) {
    // Safe because dequeue_raw_buffer returns null or a valid buffer owned until queue_raw_buffer.
    #[allow(unsafe_code)]
    let raw_buf = unsafe { stream.dequeue_raw_buffer() };
    if raw_buf.is_null() {
        return;
    }
    #[cfg(test)]
    crate::rt_guard::record_live_silence_call();
    // Safe because raw_buf is non-null and exclusively dequeued for this callback.
    #[allow(unsafe_code)]
    unsafe {
        fill_raw_silence(raw_buf);
        stream.queue_raw_buffer(raw_buf);
    }
}

/// Real-time PipeWire `.process` callback body, factored for direct unit testing of the
/// stale-backend gate (D5-N2) and zero-alloc/zero-lock RT guard (D5-N4).
#[inline]
fn process_stream_rt<SilenceFn, FillFn, DelayFn, SignalFn>(
    renderer: &mut Renderer,
    backend_gen: u64,
    rate: u32,
    fill_silence: SilenceFn,
    fill_buffer: FillFn,
    query_delay: DelayFn,
    signal_deactivate: SignalFn,
) where
    SilenceFn: FnOnce(),
    FillFn: FnOnce(&mut Renderer) -> crate::out::RenderedQuantum,
    DelayFn: FnOnce() -> Option<u64>,
    SignalFn: FnOnce(),
{
    // Gate the entire process callback on backend_gen so detached threads output silence without
    // touching underruns or pause ramp state (D5-N2).
    if !renderer.shared().is_current_backend(backend_gen) {
        fill_silence();
        return;
    }
    let rendered = fill_buffer(renderer);
    let quantum_frames = rendered.byte_len / STRIDE;
    // Publish updated delay before advancing rendered frames so clock never jumps (D-N4, B7-N3).
    let delay = query_delay();
    renderer.shared().note_rendered_for(
        backend_gen,
        rendered.applied_epoch,
        rendered.rendered_frames,
        quantum_frames,
        rendered.first_frame_offset,
        rate,
        delay,
    );
    // Wake main loop via lock-free eventfd once the pause declick ramp finishes (R3-1).
    if renderer.shared().is_current_backend(backend_gen)
        && renderer.shared().should_signal_deactivate()
    {
        signal_deactivate();
    }
}

#[inline]
#[allow(unsafe_code)]
unsafe fn fill_raw_buffer(
    raw_buf: *mut pw::sys::pw_buffer,
    renderer: &mut Renderer,
    backend_gen: u64,
) -> crate::out::RenderedQuantum {
    let mut rendered = crate::out::RenderedQuantum::default();
    let requested = unsafe { (*raw_buf).requested };
    let spa_buf = unsafe { (*raw_buf).buffer };
    if !spa_buf.is_null()
        && unsafe { (*spa_buf).n_datas } > 0
        && !unsafe { (*spa_buf).datas }.is_null()
    {
        let data = unsafe { &mut *(*spa_buf).datas };
        if !data.data.is_null() && !data.chunk.is_null() {
            let max_bytes = data.maxsize as usize;
            let max_frames = max_bytes / STRIDE;
            let want_frames =
                if requested > 0 { (requested as usize).min(max_frames) } else { max_frames };
            let target_bytes = want_frames * STRIDE;
            let slice =
                unsafe { std::slice::from_raw_parts_mut(data.data.cast::<u8>(), target_bytes) };
            rendered = renderer.render_bytes_staged_for(backend_gen, slice);
            let frames = rendered.byte_len / STRIDE;
            unsafe {
                (*data.chunk).offset = 0;
                (*data.chunk).stride = STRIDE as i32;
                (*data.chunk).size = rendered.byte_len as u32;
                (*raw_buf).size = frames as u64;
            }
        }
    }
    rendered
}

fn fill_stream_buffer(
    stream: &pw::stream::StreamRef,
    renderer: &mut Renderer,
    backend_gen: u64,
) -> crate::out::RenderedQuantum {
    // Safe because dequeue_raw_buffer returns null or a valid buffer owned until queue_raw_buffer.
    #[allow(unsafe_code)]
    let raw_buf = unsafe { stream.dequeue_raw_buffer() };
    if raw_buf.is_null() {
        return crate::out::RenderedQuantum::default();
    }
    // Safe because raw_buf is non-null and exclusively dequeued for this callback.
    #[allow(unsafe_code)]
    unsafe {
        let rendered = fill_raw_buffer(raw_buf, renderer, backend_gen);
        stream.queue_raw_buffer(raw_buf);
        rendered
    }
}

fn ready_on_stream_state(state: StreamState, app_paused: bool) -> bool {
    match state {
        StreamState::Streaming => true,
        StreamState::Paused => app_paused,
        _ => false,
    }
}

// Cold PipeWire state-change callback on the non-RT main loop.
#[allow(clippy::disallowed_methods)]
fn handle_stream_state_change(
    next: pw::stream::StreamState,
    shared: &OutShared,
    backend_gen: u64,
    signaled: &Cell<bool>,
    ready: &mpsc::SyncSender<Result<(), OutError>>,
) -> bool {
    match next {
        pw::stream::StreamState::Error(msg) => {
            shared.set_stream_state_for(backend_gen, StreamState::Failed);
            shared.set_stream_error_for(backend_gen, Some(msg.to_owned()));
            if !signaled.replace(true) {
                let _ = ready.try_send(Err(OutError::StreamError(msg.to_owned())));
            }
            true
        }
        pw::stream::StreamState::Unconnected => {
            shared.set_stream_state_for(backend_gen, StreamState::Disconnected);
            false
        }
        pw::stream::StreamState::Connecting => {
            shared.set_stream_state_for(backend_gen, StreamState::Connecting);
            false
        }
        pw::stream::StreamState::Paused => {
            shared.set_stream_state_for(backend_gen, StreamState::Paused);
            // Only signal ready on Paused when the app requested pause (PW-M2).
            if ready_on_stream_state(StreamState::Paused, shared.paused())
                && !signaled.replace(true)
            {
                let _ = ready.try_send(Ok(()));
            }
            false
        }
        pw::stream::StreamState::Streaming => {
            shared.set_stream_state_for(backend_gen, StreamState::Streaming);
            #[cfg(test)]
            if take_suppress_ready_for(shared) {
                return false;
            }
            if ready_on_stream_state(StreamState::Streaming, shared.paused())
                && !signaled.replace(true)
            {
                let _ = ready.try_send(Ok(()));
            }
            false
        }
    }
}

fn at_stage(stage: PwStage) -> impl Fn(pw::Error) -> OutError {
    move |source| OutError::PipeWire { stage, source }
}

fn sink_name(value: &str) -> Option<&str> {
    let key_idx = value.find("\"name\"")?;
    let after_key = &value[key_idx + 6..];
    let colon_idx = after_key.find(':')?;
    let after_colon = &after_key[colon_idx + 1..];
    let open = after_colon.find('"')? + 1;
    let body = &after_colon[open..];
    let mut escaped = false;
    for (byte_idx, byte) in body.bytes().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if byte == b'\\' {
            escaped = true;
            continue;
        }
        if byte == b'"' {
            return Some(&body[..byte_idx]);
        }
    }
    None
}

#[derive(Default)]
struct Sinks {
    nodes: Vec<(u32, String, String)>,
    default: Option<String>,
}

impl Sinks {
    #[allow(clippy::disallowed_methods)]
    fn route(&self) -> Option<(String, String)> {
        let name = self.default.as_deref()?;
        let description = self
            .nodes
            .iter()
            .find(|(_, held, _)| held == name)
            .map_or(name, |(_, _, desc)| desc.as_str());
        Some((name.to_owned(), description.to_owned()))
    }
}

#[allow(clippy::disallowed_methods)]
fn build_params(rate: u32) -> Result<(Vec<u8>, Vec<u8>), OutError> {
    use pw::spa::pod::serialize::PodSerializer;
    use pw::spa::pod::{Object, Property, PropertyFlags, Value};
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(rate);
    info.set_channels(CHANNELS as u32);
    let mut position = [0u32; 64];
    position[0] = spa_sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa_sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);

    let format = Value::Object(Object {
        type_: spa_sys::SPA_TYPE_OBJECT_Format,
        id: spa_sys::SPA_PARAM_EnumFormat,
        properties: info.into(),
    });
    let int_prop = |key: u32, value: i32| Property {
        key,
        flags: PropertyFlags::empty(),
        value: Value::Int(value),
    };
    let buffers = Value::Object(Object {
        type_: spa_sys::SPA_TYPE_OBJECT_ParamBuffers,
        id: spa_sys::SPA_PARAM_Buffers,
        properties: vec![
            int_prop(spa_sys::SPA_PARAM_BUFFERS_buffers, 2),
            int_prop(spa_sys::SPA_PARAM_BUFFERS_blocks, 1),
            int_prop(spa_sys::SPA_PARAM_BUFFERS_size, (QUANTUM as usize * STRIDE) as i32),
            int_prop(spa_sys::SPA_PARAM_BUFFERS_stride, STRIDE as i32),
        ],
    });
    let format_bytes = PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &format)
        .map_err(|_| OutError::Params("format pod serialize"))?
        .0
        .into_inner();
    let buffer_bytes = PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &buffers)
        .map_err(|_| OutError::Params("buffer pod serialize"))?
        .0
        .into_inner();
    Ok((format_bytes, buffer_bytes))
}

#[derive(Clone, Copy)]
struct RendererSlot(*mut Renderer);

// Safe because only the PipeWire process callback accesses the pointer while the stream runs.
#[allow(unsafe_code)]
unsafe impl Send for RendererSlot {}

#[derive(Clone, Copy)]
struct EventSignal {
    loop_ptr: *mut pw::sys::pw_loop,
    source_ptr: *mut spa_sys::spa_source,
}

// Safe because spa_loop_utils_signal_event writes an eventfd and outlives the stream listener.
#[allow(unsafe_code)]
unsafe impl Send for EventSignal {}

impl EventSignal {
    fn new(loop_ref: &pw::loop_::LoopRef, source: &pw::loop_::EventSource<'_>) -> Self {
        Self { loop_ptr: loop_ref.as_raw_ptr(), source_ptr: source.as_ptr() }
    }

    fn signal(&self) {
        #[cfg(test)]
        crate::rt_guard::record_live_signal_call();
        // Safe because loop_ptr and source_ptr stay valid until the stream disconnects and unlinks.
        #[allow(unsafe_code)]
        unsafe {
            let utils = (*self.loop_ptr).utils;
            if !utils.is_null() {
                let mut iface = (*utils).iface;
                let _ = spa::spa_interface_call_method!(
                    &mut iface as *mut spa_sys::spa_interface,
                    spa_sys::spa_loop_utils_methods,
                    signal_event,
                    self.source_ptr
                );
            }
        }
    }
}

#[allow(clippy::disallowed_methods, clippy::too_many_lines)]
fn run_loop(
    stream_name: &str,
    slot: RendererSlot,
    rate: u32,
    backend_gen: u64,
    commands: pw::channel::Receiver<PwCmd>,
    ready: &mpsc::SyncSender<Result<(), OutError>>,
) -> Result<(), OutError> {
    pw::init();
    let mainloop = pw::main_loop::MainLoop::new(None).map_err(at_stage(PwStage::MainLoop))?;
    let context = pw::context::Context::new(&mainloop).map_err(at_stage(PwStage::Context))?;
    let core = context.connect(None).map_err(at_stage(PwStage::Connect))?;
    let latency = format!("{QUANTUM}/{rate}");
    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_ROLE => "Movie",
        *pw::keys::MEDIA_CATEGORY => "Playback",
        *pw::keys::NODE_LATENCY => latency.as_str(),
    };
    let stream = Rc::new(
        pw::stream::Stream::new(&core, stream_name, props)
            .map_err(at_stage(PwStage::CreateStream))?,
    );
    // Safe because stream has not connected yet and nothing else accesses renderer.
    #[allow(unsafe_code)]
    let shared = Arc::clone(unsafe { &*slot.0 }.shared());
    let _route_watch = core
        .get_registry()
        .ok()
        .map(|registry| watch_default_sink(Rc::new(registry), Arc::clone(&shared), backend_gen));

    // RT-safe eventfd wakeup for pause deactivation so RT never locks the command channel (R3-1).
    let shared_for_deactivate = Arc::clone(&shared);
    let stream_for_deactivate = Rc::clone(&stream);
    let deactivate_event = mainloop.loop_().add_event(move || {
        if shared_for_deactivate.is_current_backend(backend_gen)
            && shared_for_deactivate.take_pending_deactivate()
        {
            let _ = stream_for_deactivate.set_active(false);
        }
    });
    let deactivate_signal = EventSignal::new(mainloop.loop_(), &deactivate_event);

    let signaled = Rc::new(Cell::new(false));
    let ready_for_core = ready.clone();
    let shared_for_core = Arc::clone(&shared);
    let weak_loop_core = mainloop.downgrade();
    let signaled_core = Rc::clone(&signaled);
    let _core_listener = core
        .add_listener_local()
        .error(move |id, _seq, _res, message| {
            if id == pw::core::PW_ID_CORE {
                shared_for_core.set_stream_state_for(backend_gen, StreamState::Failed);
                shared_for_core.set_stream_error_for(backend_gen, Some(message.to_owned()));
                if !signaled_core.replace(true) {
                    let _ = ready_for_core.try_send(Err(OutError::StreamError(message.to_owned())));
                }
                if let Some(active) = weak_loop_core.upgrade() {
                    active.quit();
                }
            }
        })
        .register();

    let ready_for_stream = ready.clone();
    let shared_for_stream = Arc::clone(&shared);
    let weak_loop_stream = mainloop.downgrade();
    let signaled_stream = Rc::clone(&signaled);
    let listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(move |_stream, (), _old, next| {
            let should_quit = handle_stream_state_change(
                next,
                &shared_for_stream,
                backend_gen,
                &signaled_stream,
                &ready_for_stream,
            );
            if should_quit && let Some(active) = weak_loop_stream.upgrade() {
                active.quit();
            }
        })
        .process(move |stream, ()| {
            // Safe because a single process callback owns mutable access while stream runs.
            #[allow(unsafe_code)]
            let renderer = unsafe { &mut *slot.0 };
            #[cfg(test)]
            let _live_guard = crate::rt_guard::enter_live_rt_callback(renderer.shared());
            process_stream_rt(
                renderer,
                backend_gen,
                rate,
                || fill_stream_silence(stream),
                |rend| fill_stream_buffer(stream, rend, backend_gen),
                || query_delay_ns(stream, rate),
                || deactivate_signal.signal(),
            );
        })
        .register()
        .map_err(at_stage(PwStage::RegisterListener))?;

    let (format_buf, buffer_buf) = build_params(rate)?;
    let format_pod = Pod::from_bytes(&format_buf).ok_or(OutError::Params("format pod parse"))?;
    let buffer_pod = Pod::from_bytes(&buffer_buf).ok_or(OutError::Params("buffer pod parse"))?;
    let mut param_pods = [format_pod, buffer_pod];
    stream
        .connect(
            spa::utils::Direction::Output,
            None,
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut param_pods,
        )
        .map_err(at_stage(PwStage::ConnectStream))?;

    let stream_for_cmd = Rc::clone(&stream);
    let weak_loop = mainloop.downgrade();
    let _cmd_watch = commands.attach(mainloop.loop_(), move |command| match command {
        PwCmd::Quit => {
            if let Some(active) = weak_loop.upgrade() {
                active.quit();
            }
        }
        PwCmd::Flush => {
            let _ = stream_for_cmd.flush(false);
        }
        PwCmd::SetActive(active) => {
            let _ = stream_for_cmd.set_active(active);
        }
    });
    mainloop.run();
    let _ = stream.disconnect();
    drop(listener);
    drop(deactivate_event);
    Ok(())
}

// Listeners are declared before their proxies so hooks unlink before proxy destruction.
struct RouteWatch {
    _metadata: Rc<RefCell<Option<(pw::metadata::MetadataListener, pw::metadata::Metadata)>>>,
    _listener: pw::registry::Listener,
    _registry: Rc<pw::registry::Registry>,
}

#[allow(clippy::disallowed_methods)]
fn watch_default_sink(
    registry: Rc<pw::registry::Registry>,
    shared: Arc<OutShared>,
    backend_gen: u64,
) -> RouteWatch {
    let sinks = Rc::new(RefCell::new(Sinks::default()));
    let metadata = Rc::new(RefCell::new(None));
    let weak_reg = Rc::downgrade(&registry);
    let publish = {
        let (sinks, shared) = (Rc::clone(&sinks), Arc::clone(&shared));
        Rc::new(move || shared.set_route_for(backend_gen, sinks.borrow().route()))
    };
    let listener = {
        let (sinks, metadata, publish, removed_sinks, removed_publish) = (
            Rc::clone(&sinks),
            Rc::clone(&metadata),
            Rc::clone(&publish),
            Rc::clone(&sinks),
            Rc::clone(&publish),
        );
        registry
            .add_listener_local()
            .global(move |global| {
                let props = global.props.as_ref();
                let prop = |key: &str| props.and_then(|map| map.get(key));
                match &global.type_ {
                    pw::types::ObjectType::Node if prop("media.class") == Some("Audio/Sink") => {
                        let name = prop("node.name").unwrap_or_default().to_owned();
                        let description = prop("node.description").unwrap_or(&name).to_owned();
                        sinks.borrow_mut().nodes.push((global.id, name, description));
                        publish();
                    }
                    pw::types::ObjectType::Metadata if prop("metadata.name") == Some("default") => {
                        let Some(active_reg) = weak_reg.upgrade() else {
                            return;
                        };
                        let Ok(bound) = active_reg.bind::<pw::metadata::Metadata, _>(global) else {
                            return;
                        };
                        let (sinks, publish) = (Rc::clone(&sinks), Rc::clone(&publish));
                        let property = bound
                            .add_listener_local()
                            .property(move |_subject, key, _type, value| {
                                if key == Some("default.audio.sink") {
                                    sinks.borrow_mut().default =
                                        value.and_then(sink_name).map(str::to_owned);
                                    publish();
                                }
                                0
                            })
                            .register();
                        *metadata.borrow_mut() = Some((property, bound));
                    }
                    _ => {}
                }
            })
            .global_remove(move |node_id| {
                let mut held = removed_sinks.borrow_mut();
                let before = held.nodes.len();
                held.nodes.retain(|(id, ..)| *id != node_id);
                let changed = held.nodes.len() != before;
                drop(held);
                if changed {
                    removed_publish();
                }
            })
            .register()
    };
    RouteWatch { _metadata: metadata, _listener: listener, _registry: registry }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn out_delay_ns_handles_units_zero_denom_negative_and_queued() {
        #[allow(unsafe_code)]
        let mut time: pw::sys::pw_time = unsafe { std::mem::zeroed() };
        time.rate.num = 1;
        time.rate.denom = 48_000;
        time.delay = 480;
        time.queued = 960;
        time.buffered = 480;
        assert_eq!(out_delay_ns(&time, 48_000), 40_000_000);

        time.rate.denom = 0;
        assert_eq!(out_delay_ns(&time, 48_000), 30_000_000);

        time.rate.denom = 48_000;
        time.delay = -100;
        time.queued = 0;
        time.buffered = 0;
        assert_eq!(out_delay_ns(&time, 48_000), 0);
    }

    #[test]
    fn sink_name_parses_json_escaped_quotes_and_missing_key() {
        assert_eq!(
            sink_name(r#"{"name":"alsa_output.pci-0000_00_1f"}"#),
            Some("alsa_output.pci-0000_00_1f")
        );
        assert_eq!(sink_name(r#"{"name": "sink\"quoted\""}"#), Some(r#"sink\"quoted\""#));
        assert_eq!(sink_name(r#"{"other":"foo"}"#), None);
        assert_eq!(sink_name("not json"), None);
    }

    #[test]
    fn build_params_serializes_valid_pods() {
        let (format_bytes, buffer_bytes) = build_params(48_000).unwrap();
        assert!(Pod::from_bytes(&format_bytes).is_some());
        assert!(Pod::from_bytes(&buffer_bytes).is_some());
    }

    #[test]
    fn sinks_route_resolves_description_and_falls_back_to_name() {
        let mut sinks = Sinks::default();
        assert_eq!(sinks.route(), None);

        sinks.default = Some("sink.a".to_owned());
        assert_eq!(sinks.route(), Some(("sink.a".to_owned(), "sink.a".to_owned())));

        sinks.nodes.push((7, "sink.a".to_owned(), "Living Room HDMI".to_owned()));
        assert_eq!(sinks.route(), Some(("sink.a".to_owned(), "Living Room HDMI".to_owned())));
    }

    #[test]
    fn ready_on_paused_requires_app_requested_pause() {
        // Ready on Paused must only fire when the app requested pause (PW-M2).
        assert!(!ready_on_stream_state(StreamState::Paused, false));
        assert!(ready_on_stream_state(StreamState::Paused, true));
        assert!(ready_on_stream_state(StreamState::Streaming, false));
        assert!(ready_on_stream_state(StreamState::Streaming, true));
        assert!(!ready_on_stream_state(StreamState::Connecting, true));
        assert!(!ready_on_stream_state(StreamState::Failed, true));
    }

    #[test]
    fn state_changed_paused_callback_only_signals_ready_when_app_paused() {
        let out = crate::out::AudioOut::device("pw-m2-test", crate::out::OutConfig::default());
        let shared = Arc::clone(out.shared());
        let backend_gen = shared.begin_backend_gen();
        let signaled = Cell::new(false);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);

        // Unpaused app receiving Paused from PipeWire must NOT signal ready (PW-M2).
        shared.set_paused(false);
        assert!(!handle_stream_state_change(
            pw::stream::StreamState::Paused,
            &shared,
            backend_gen,
            &signaled,
            &ready_tx,
        ));
        assert!(!signaled.get());
        assert!(ready_rx.try_recv().is_err());

        // App-requested pause receiving Paused MUST signal ready (PW-M2).
        shared.set_paused(true);
        assert!(!handle_stream_state_change(
            pw::stream::StreamState::Paused,
            &shared,
            backend_gen,
            &signaled,
            &ready_tx,
        ));
        assert!(signaled.get());
        assert!(matches!(ready_rx.try_recv(), Ok(Ok(()))));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn rt_deactivate_uses_event_signal_without_command_channel_send() {
        use crate::out::{AudioOut, OutConfig};
        use crate::rt_guard::count_rt_allocs;

        // Verify EventSignal wakes a PipeWire main loop with zero allocs/deallocs (R3-1, D5-N4).
        pw::init();
        let mainloop = pw::main_loop::MainLoop::new(None).unwrap();
        let fired = Rc::new(Cell::new(false));
        let fired_cb = Rc::clone(&fired);
        let weak_loop = mainloop.downgrade();
        let event = mainloop.loop_().add_event(move || {
            fired_cb.set(true);
            if let Some(active) = weak_loop.upgrade() {
                active.quit();
            }
        });
        let weak_timeout_loop = mainloop.downgrade();
        let quit_timer = mainloop.loop_().add_timer(move |_expirations| {
            if let Some(active) = weak_timeout_loop.upgrade() {
                active.quit();
            }
        });
        let _ = quit_timer.update_timer(Some(Duration::from_secs(1)), None);
        let signal = EventSignal::new(mainloop.loop_(), &event);
        let waker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            let ((), signal_allocs) = count_rt_allocs(|| {
                signal.signal();
            });
            signal_allocs
        });
        mainloop.run();
        let signal_allocs = waker.join().unwrap();
        assert!(fired.get(), "EventSignal did not wake mainloop within 1s");
        assert_eq!(
            signal_allocs, 0,
            "EventSignal::signal allocated or freed {signal_allocs} times"
        );

        // Exercise fill_raw_silence and fill_raw_buffer under count_rt_allocs without a daemon.
        let (mut out, mut renderer) = AudioOut::capture(OutConfig::default());
        out.open(48_000).unwrap();
        let active_gen = out.shared().begin_backend_gen();
        let tone = [0.25f32; 256 * CHANNELS];
        assert_eq!(out.producer().push(&tone), tone.len());
        let mut backing = [0xAAu8; 256 * STRIDE];
        #[allow(unsafe_code)]
        let mut chunk: spa_sys::spa_chunk = unsafe { std::mem::zeroed() };
        #[allow(unsafe_code)]
        let mut spa_data: spa_sys::spa_data = unsafe { std::mem::zeroed() };
        spa_data.data = backing.as_mut_ptr().cast();
        spa_data.maxsize = backing.len() as u32;
        spa_data.chunk = &raw mut chunk;
        #[allow(unsafe_code)]
        let mut spa_buf: spa_sys::spa_buffer = unsafe { std::mem::zeroed() };
        spa_buf.n_datas = 1;
        spa_buf.datas = &raw mut spa_data;
        #[allow(unsafe_code)]
        let mut raw_buf: pw::sys::pw_buffer = unsafe { std::mem::zeroed() };
        raw_buf.buffer = &raw mut spa_buf;
        raw_buf.requested = 256;
        let ((), raw_fill_allocs) = count_rt_allocs(|| {
            // Safe because raw_buf and its backing arrays live on the stack for this call.
            #[allow(unsafe_code)]
            unsafe {
                fill_raw_silence(&raw mut raw_buf);
                let _ = fill_raw_buffer(&raw mut raw_buf, &mut renderer, active_gen);
            }
        });
        assert_eq!(
            raw_fill_allocs, 0,
            "fill_raw_silence or fill_raw_buffer allocated or freed {raw_fill_allocs} times"
        );
        assert_eq!(chunk.size as usize, 256 * STRIDE);

        // Guard against reintroducing locks, allocations, logs, drops, or channel sends across all
        // RT sections in pw.rs, out.rs, and ring.rs (R3-1, D5-N2, D5-N4, D7-N2, D9-N1, D9-N2).
        fn extract_brace_block<'a>(source: &'a str, needle: &str) -> &'a str {
            let found = source.find(needle);
            assert!(found.is_some(), "RT scan could not find {needle}");
            let start = found.unwrap();
            let bytes = source.as_bytes();
            let mut idx = start;
            let mut depth = 0usize;
            let mut seen_open = false;
            while idx < bytes.len() {
                if bytes[idx] == b'/' && idx + 1 < bytes.len() && bytes[idx + 1] == b'/' {
                    idx += 2;
                    while idx < bytes.len() && bytes[idx] != b'\n' {
                        idx += 1;
                    }
                    continue;
                }
                if bytes[idx] == b'/' && idx + 1 < bytes.len() && bytes[idx + 1] == b'*' {
                    idx += 2;
                    let mut block_depth = 1usize;
                    while idx + 1 < bytes.len() && block_depth > 0 {
                        if bytes[idx] == b'/' && bytes[idx + 1] == b'*' {
                            block_depth += 1;
                            idx += 2;
                        } else if bytes[idx] == b'*' && bytes[idx + 1] == b'/' {
                            block_depth -= 1;
                            idx += 2;
                        } else {
                            idx += 1;
                        }
                    }
                    continue;
                }
                if bytes[idx] == b'"' {
                    idx += 1;
                    while idx < bytes.len() {
                        if bytes[idx] == b'\\' {
                            idx += 2;
                        } else if bytes[idx] == b'"' {
                            idx += 1;
                            break;
                        } else {
                            idx += 1;
                        }
                    }
                    continue;
                }
                if bytes[idx] == b'r'
                    && idx + 1 < bytes.len()
                    && (bytes[idx + 1] == b'"' || bytes[idx + 1] == b'#')
                {
                    let mut probe = idx + 1;
                    let mut hashes = 0usize;
                    while probe < bytes.len() && bytes[probe] == b'#' {
                        hashes += 1;
                        probe += 1;
                    }
                    if probe < bytes.len() && bytes[probe] == b'"' {
                        idx = probe + 1;
                        while idx < bytes.len() {
                            if bytes[idx] == b'"' {
                                let mut matched = 0usize;
                                while matched < hashes
                                    && idx + 1 + matched < bytes.len()
                                    && bytes[idx + 1 + matched] == b'#'
                                {
                                    matched += 1;
                                }
                                if matched == hashes {
                                    idx += 1 + hashes;
                                    break;
                                }
                            }
                            idx += 1;
                        }
                        continue;
                    }
                }
                if bytes[idx] == b'\'' {
                    if idx + 2 < bytes.len() && bytes[idx + 1] == b'\\' {
                        idx += 3;
                        while idx < bytes.len() && bytes[idx] != b'\'' {
                            idx += 1;
                        }
                        if idx < bytes.len() {
                            idx += 1;
                        }
                        continue;
                    }
                    if idx + 2 < bytes.len() && bytes[idx + 2] == b'\'' {
                        idx += 3;
                        continue;
                    }
                }
                if bytes[idx] == b'{' {
                    seen_open = true;
                    depth += 1;
                } else if bytes[idx] == b'}' && seen_open {
                    depth -= 1;
                    if depth == 0 {
                        return &source[start..=idx];
                    }
                }
                idx += 1;
            }
            assert!(
                seen_open && depth == 0,
                "RT scan found unbalanced braces for {needle} (seen_open={seen_open} depth={depth})"
            );
            ""
        }

        fn strip_rust_comments(source: &str) -> String {
            let bytes = source.as_bytes();
            let mut out = String::with_capacity(source.len());
            let mut idx = 0usize;
            while idx < bytes.len() {
                if bytes[idx] == b'/' && idx + 1 < bytes.len() && bytes[idx + 1] == b'/' {
                    idx += 2;
                    while idx < bytes.len() && bytes[idx] != b'\n' {
                        idx += 1;
                    }
                    continue;
                }
                if bytes[idx] == b'/' && idx + 1 < bytes.len() && bytes[idx + 1] == b'*' {
                    idx += 2;
                    let mut block_depth = 1usize;
                    while idx + 1 < bytes.len() && block_depth > 0 {
                        if bytes[idx] == b'/' && bytes[idx + 1] == b'*' {
                            block_depth += 1;
                            idx += 2;
                        } else if bytes[idx] == b'*' && bytes[idx + 1] == b'/' {
                            block_depth -= 1;
                            idx += 2;
                        } else {
                            if bytes[idx] == b'\n' {
                                out.push('\n');
                            }
                            idx += 1;
                        }
                    }
                    continue;
                }
                if bytes[idx] == b'"' {
                    let start = idx;
                    idx += 1;
                    while idx < bytes.len() {
                        if bytes[idx] == b'\\' {
                            idx += 2;
                        } else if bytes[idx] == b'"' {
                            idx += 1;
                            break;
                        } else {
                            idx += 1;
                        }
                    }
                    out.push_str(&source[start..idx]);
                    continue;
                }
                let ch = source[idx..].chars().next().unwrap();
                out.push(ch);
                idx += ch.len_utf8();
            }
            out
        }

        let pw_source = include_str!("pw.rs");
        let out_source = include_str!("out.rs");
        let ring_source = include_str!("ring.rs");

        let ring_capacity = extract_brace_block(ring_source, "pub fn capacity(");
        let ring_consumer = extract_brace_block(ring_source, "impl Consumer {");
        let out_render_state = extract_brace_block(out_source, "impl RenderState {");
        let pw_process = extract_brace_block(pw_source, ".process(move |stream, ()|");

        let rt_sections = [
            ("pw out_delay_ns", extract_brace_block(pw_source, "fn out_delay_ns(")),
            ("pw query_delay_ns", extract_brace_block(pw_source, "fn query_delay_ns(")),
            ("pw fill_raw_silence", extract_brace_block(pw_source, "unsafe fn fill_raw_silence(")),
            ("pw fill_stream_silence", extract_brace_block(pw_source, "fn fill_stream_silence(")),
            ("pw process_stream_rt", extract_brace_block(pw_source, "fn process_stream_rt<")),
            ("pw fill_raw_buffer", extract_brace_block(pw_source, "unsafe fn fill_raw_buffer(")),
            ("pw fill_stream_buffer", extract_brace_block(pw_source, "fn fill_stream_buffer(")),
            ("pw signal", extract_brace_block(pw_source, "fn signal(&self)")),
            ("pw process", pw_process),
            ("out elapsed_ns", extract_brace_block(out_source, "fn elapsed_ns(")),
            ("out rate", extract_brace_block(out_source, "pub fn rate(")),
            (
                "out note_rendered_for",
                extract_brace_block(out_source, "pub(crate) fn note_rendered_for("),
            ),
            (
                "out note_rendered_with_delay_at_epoch",
                extract_brace_block(out_source, "pub(crate) fn note_rendered_with_delay_at_epoch("),
            ),
            (
                "out note_silent_quantum_at_epoch",
                extract_brace_block(out_source, "fn note_silent_quantum_at_epoch("),
            ),
            (
                "out note_rendered_with_offset_at_epoch",
                extract_brace_block(
                    out_source,
                    "pub(crate) fn note_rendered_with_offset_at_epoch(",
                ),
            ),
            ("out note_rendered", extract_brace_block(out_source, "fn note_rendered(")),
            ("out volume", extract_brace_block(out_source, "pub fn volume(")),
            ("out muted", extract_brace_block(out_source, "pub fn muted(")),
            ("out paused", extract_brace_block(out_source, "pub fn paused(")),
            (
                "out mark_pause_ramp_done",
                extract_brace_block(out_source, "pub(crate) fn mark_pause_ramp_done("),
            ),
            (
                "out should_signal_deactivate",
                extract_brace_block(out_source, "pub(crate) fn should_signal_deactivate("),
            ),
            (
                "out is_current_backend",
                extract_brace_block(out_source, "pub(crate) fn is_current_backend("),
            ),
            ("out target_gain", extract_brace_block(out_source, "fn target_gain(")),
            (
                "out Renderer::shared",
                extract_brace_block(out_source, "pub fn shared(&self) -> &Arc<OutShared>"),
            ),
            (
                "out render_bytes_staged_for",
                extract_brace_block(out_source, "pub(crate) fn render_bytes_staged_for("),
            ),
            (
                "out render_bytes_with_clock",
                extract_brace_block(out_source, "fn render_bytes_with_clock("),
            ),
            ("out RenderState", out_render_state),
            ("ring flush_gen", extract_brace_block(ring_source, "pub(crate) fn flush_gen(")),
            ("ring capacity", ring_capacity),
            ("ring tail", extract_brace_block(ring_source, "pub fn tail(")),
            ("ring head", extract_brace_block(ring_source, "pub fn head(")),
            ("ring len", extract_brace_block(ring_source, "pub fn len(")),
            ("ring is_empty", extract_brace_block(ring_source, "pub fn is_empty(")),
            ("ring is_closed", extract_brace_block(ring_source, "pub fn is_closed(")),
            ("ring pack_flush_word", extract_brace_block(ring_source, "fn pack_flush_word(")),
            ("ring unpack_flush_pos", extract_brace_block(ring_source, "fn unpack_flush_pos(")),
            ("ring unpack_flush_epoch", extract_brace_block(ring_source, "fn unpack_flush_epoch(")),
            ("ring align_frames", extract_brace_block(ring_source, "fn align_frames(")),
            ("ring wrap_add", extract_brace_block(ring_source, "fn wrap_add(")),
            ("ring wrap_sub", extract_brace_block(ring_source, "fn wrap_sub(")),
            ("ring wrap_max", extract_brace_block(ring_source, "fn wrap_max(")),
            ("ring consumer", ring_consumer),
        ];
        assert!(
            out_render_state.contains("fn apply_flush_reset(")
                && out_render_state.contains("fn render_for(")
                && out_render_state.contains("fn render_paused(")
                && out_render_state.contains("fn ramp(")
                && ring_capacity.contains("self.cells.len()")
                && ring_consumer.contains("fn pull_with_gen(")
                && ring_consumer.contains("fn take_flush_with_gen(")
                && ring_consumer.contains("seen_flush.0.store(applied_gen"),
            "RT token scan missed one or more real RT callees or tail sentinels"
        );
        // Static scan residual covers aliased imports, unscanned helpers, and library locks.
        let forbidden = [
            ".send(",
            "try_send(",
            "PwCmd::",
            ".lock(",
            ".try_lock(",
            ".read(",
            ".write(",
            "Mutex",
            "RwLock",
            "Once",
            "call_once(",
            "OnceLock",
            "LazyLock",
            ".with(",
            "thread::",
            ".flush(",
            "Vec::",
            "vec![",
            ".to_vec(",
            ".to_string(",
            ".to_owned(",
            "Arc::new(",
            "String::",
            "Box::",
            "format!(",
            "print!(",
            "println!(",
            "eprint!(",
            "eprintln!(",
            "dbg!(",
            "stderr(",
            "stdout(",
            "io::Write",
            "write_all(",
            "write!(",
            "writeln!(",
            "std::io::",
            "drop(",
            "stream_error(",
            "route(",
        ];
        fn contains_forbidden(code: &str, token: &str) -> bool {
            if token != "Once" {
                return code.contains(token);
            }
            let bytes = code.as_bytes();
            code.match_indices(token).any(|(pos, _)| {
                pos == 0 || !(bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_')
            })
        }

        for (label, section) in rt_sections {
            let code = strip_rust_comments(section);
            for token in forbidden {
                assert!(
                    !contains_forbidden(&code, token),
                    "RT section {label} contains forbidden token {token}"
                );
            }
        }
        assert!(
            pw_process.contains("process_stream_rt(")
                && pw_process.contains("deactivate_signal.signal()")
                && pw_process.contains("fill_stream_silence(stream)"),
            ".process must route through process_stream_rt with EventSignal and silence gate"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn process_stream_rt_gates_stale_backend_and_runs_lock_and_alloc_free() {
        use crate::out::{AudioOut, CHANNELS, OutConfig};
        use crate::rt_guard::count_rt_allocs;

        // Verify the RT guard catches deallocations too (D7-N2).
        let preallocated = Box::new([7u8; 64]);
        let ((), dealloc_hits) = count_rt_allocs(|| {
            drop(preallocated);
        });
        assert!(dealloc_hits >= 1, "D7-N2 regression: RT guard missed dealloc on guarded thread");

        let cfg = OutConfig { ring_secs: 0.4, ..OutConfig::default() };
        let (mut out, mut renderer) = AudioOut::capture(cfg);
        out.open(48_000).unwrap();
        let shared = Arc::clone(out.shared());
        let active_gen = shared.begin_backend_gen();

        let frames = vec![0.4f32; 512 * CHANNELS];
        let large_frames = vec![0.3f32; (8192 + 512) * CHANNELS];
        assert_eq!(out.producer().push(&frames), frames.len());
        let mut pcm_bytes = vec![0u8; 512 * CHANNELS * 4];
        let mut big_pcm_bytes = vec![0u8; (8192 + 512) * CHANNELS * 4];
        let mut silence_calls = 0usize;
        let mut fill_calls = 0usize;
        let mut deactivate_calls = 0usize;

        // 1. Active render, non-unity gain ramp, flush/declick, multi-chunk, silent drain, EOS
        //    free-run, and pause deactivate must perform ZERO heap allocs/deallocs and acquire ZERO
        //    OutShared mutexes (D5-N4, D7-N2).
        let ((), allocs) = count_rt_allocs(|| {
            process_stream_rt(
                &mut renderer,
                active_gen,
                48_000,
                || silence_calls += 1,
                |rend| {
                    fill_calls += 1;
                    rend.render_bytes_staged_for(active_gen, &mut pcm_bytes)
                },
                || Some(20_000_000),
                || deactivate_calls += 1,
            );
            // Non-unity gain ramp + flush/declick branch (D7-N2).
            shared.set_volume(0.35);
            let _ = out.producer().push(&frames);
            let _ = out.flush_and_reset_clock(100_000_000);
            let _ = out.producer().push(&frames);
            process_stream_rt(
                &mut renderer,
                active_gen,
                48_000,
                || silence_calls += 1,
                |rend| {
                    fill_calls += 1;
                    rend.render_bytes_staged_for(active_gen, &mut pcm_bytes)
                },
                || Some(20_000_000),
                || deactivate_calls += 1,
            );
            // Multi-chunk (> SCRATCH_FRAMES) branch (D7-N2).
            let _ = out.producer().push(&large_frames);
            process_stream_rt(
                &mut renderer,
                active_gen,
                48_000,
                || silence_calls += 1,
                |rend| {
                    fill_calls += 1;
                    rend.render_bytes_staged_for(active_gen, &mut big_pcm_bytes)
                },
                || Some(200_000_000),
                || deactivate_calls += 1,
            );
            // Silent callback on empty ring + EOS free-run branch.
            shared.enter_eos_free_run(profluens_core::time::Timestamp::from_millis(200));
            process_stream_rt(
                &mut renderer,
                active_gen,
                48_000,
                || silence_calls += 1,
                |rend| {
                    fill_calls += 1;
                    rend.render_bytes_staged_for(active_gen, &mut pcm_bytes)
                },
                || Some(10_000_000),
                || deactivate_calls += 1,
            );
            // Pause ramp + deactivate signal path.
            shared.set_paused(true);
            shared.request_pause_deactivate();
            for _ in 0..2 {
                process_stream_rt(
                    &mut renderer,
                    active_gen,
                    48_000,
                    || silence_calls += 1,
                    |rend| {
                        fill_calls += 1;
                        rend.render_bytes_staged_for(active_gen, &mut pcm_bytes)
                    },
                    || Some(10_000_000),
                    || deactivate_calls += 1,
                );
            }
        });
        assert_eq!(
            allocs, 0,
            "D5-N4/D7-N2 regression: RT process_stream_rt path allocated/freed {allocs} times"
        );
        assert_eq!(silence_calls, 0);
        assert_eq!(fill_calls, 6);
        assert!(deactivate_calls >= 1);

        // 2. Stale backend_gen must hit fill_silence directly at the pw.rs .process gate without
        //    even entering fill_buffer (D5-N2).
        let _newer_gen = shared.begin_backend_gen();
        let mut stale_silence = 0usize;
        let mut stale_fill = 0usize;
        let mut stale_deactivate = 0usize;
        let ((), stale_allocs) = count_rt_allocs(|| {
            process_stream_rt(
                &mut renderer,
                active_gen,
                48_000,
                || stale_silence += 1,
                |_rend| {
                    stale_fill += 1;
                    crate::out::RenderedQuantum {
                        byte_len: 512 * STRIDE,
                        ..crate::out::RenderedQuantum::default()
                    }
                },
                || None,
                || stale_deactivate += 1,
            );
        });
        assert_eq!(stale_allocs, 0);
        assert_eq!(
            stale_silence, 1,
            "D5-N2 regression: stale backend did not call fill_stream_silence at .process gate"
        );
        assert_eq!(
            stale_fill, 0,
            "D5-N2 regression: stale backend entered fill_stream_buffer past .process gate"
        );
        assert_eq!(stale_deactivate, 0);
    }

    #[test]
    fn b8_n3_process_stream_rt_forwards_first_frame_offset_into_delay() {
        use profluens_core::clock::Clock;

        use crate::out::{AudioOut, CHANNELS, OutConfig, set_after_render_chunk_hook};
        use crate::rt_guard::count_rt_allocs;

        let cfg = OutConfig { ring_secs: 0.5, ..OutConfig::default() };
        let (mut out, mut renderer) = AudioOut::capture(cfg);
        out.open(48_000).unwrap();
        let out = std::rc::Rc::new(out);
        let shared = Arc::clone(out.shared());
        let active_gen = shared.begin_backend_gen();

        // Fill > 1 scratch chunk (8192 + 1024 = 9216 frames) and fire a flush between chunks.
        let chunk_one = vec![0.4f32; 8192 * CHANNELS];
        let chunk_two = vec![0.6f32; 1024 * CHANNELS];
        assert_eq!(out.producer().push(&chunk_one), chunk_one.len());
        let out_for_hook = std::rc::Rc::clone(&out);
        let post_flush_audio = chunk_two.clone();
        set_after_render_chunk_hook(Box::new(move || {
            let _ = out_for_hook.flush_and_reset_clock(500_000_000);
            assert_eq!(out_for_hook.producer().push(&post_flush_audio), post_flush_audio.len());
        }));

        let mut big_pcm_bytes = vec![0u8; 9216 * STRIDE];
        let mut silence_calls = 0usize;
        let mut deactivate_calls = 0usize;
        let ((), allocs) = count_rt_allocs(|| {
            process_stream_rt(
                &mut renderer,
                active_gen,
                48_000,
                || silence_calls += 1,
                |rend| rend.render_bytes_staged_for(active_gen, &mut big_pcm_bytes),
                || Some(222_000_000),
                || deactivate_calls += 1,
            );
        });
        assert_eq!(allocs, 0, "mid-quantum flush path allocated or freed {allocs} times");
        assert_eq!(silence_calls, 0);
        assert_eq!(deactivate_calls, 0);

        // With offset=8192 and rendered=1024 in a 9216-frame quantum, tail silence is 0 so
        // effective delay stays 222 ms and clock stays near 299.3 ms (not ~470 ms).
        assert_eq!(
            shared.delay_ns(),
            222_000_000,
            "process_stream_rt dropped first_frame_offset when computing delay"
        );
        let clock_ns = out.clock().now().nanos().unwrap();
        assert!(
            clock_ns < 350_000_000,
            "clock led due to missing first_frame_offset ({clock_ns} ns)"
        );
    }
}

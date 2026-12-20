use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use dicom_core::{DataElement, PrimitiveValue, VR};
use dicom_dictionary_std::{tags, uids};
use dicom_encoding::{Codec, TransferSyntaxIndex};
use dicom_object::{FileDicomObject, InMemDicomObject};
use dicom_transfer_syntax_registry::TransferSyntaxRegistry;
use dicom_ul::association::CloseSocket;
use dicom_ul::pdu::{PDataValue, PDataValueType};
use dicom_ul::{ClientAssociation, ClientAssociationOptions, Pdu};

use crate::dicom::{self, DicomData};
use crate::receivers::{Receiver, TlsMode};

pub const IMPLICIT_VR_LE: &str = "1.2.840.10008.1.2";
pub const EXPLICIT_VR_LE: &str = "1.2.840.10008.1.2.1";
const MAX_CONTEXTS_PER_ASSOCIATION: usize = 128;
const C_STORE_RQ: u16 = 0x0001;
const C_ECHO_RQ: u16 = 0x0030;
const NO_DATA_SET: u16 = 0x0101;
const DATA_SET_PRESENT: u16 = 0x0000;

pub type Dataset = FileDicomObject<InMemDicomObject>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileOutcome {
    Ok,
    Warning(String),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendEvent {
    Progress { done: usize, total: usize, current: String },
    FileResult { key: String, outcome: FileOutcome },
    Finished { cancelled: bool, error: Option<String> },
}

/// C-ECHO; returns the round trip time.
pub fn echo(receiver: &Receiver) -> Result<Duration> {
    let start = Instant::now();
    let tls = tls_config(receiver)?;
    let options = options(receiver).with_presentation_context(uids::VERIFICATION, vec![IMPLICIT_VR_LE]);
    let address = (receiver.host.as_str(), receiver.port());
    match tls {
        None => echo_on(options.establish(address).map_err(readable)?, start),
        Some(tls) => echo_on(with_tls(options, receiver, tls).establish_tls(address).map_err(readable)?, start),
    }
}

fn echo_on<S: Read + Write + CloseSocket>(mut assoc: ClientAssociation<S>, start: Instant) -> Result<Duration> {
    let pc_id = assoc
        .presentation_contexts()
        .first()
        .map(|pc| pc.id)
        .context("receiver rejected Verification")?;
    send_command(&mut assoc, pc_id, echo_rq()?)?;
    let status = response_status(&receive_response(&mut assoc)?)?;
    let elapsed = start.elapsed();
    let _ = assoc.release();
    if status != 0 {
        bail!("echo failed with status 0x{status:04X}");
    }
    Ok(elapsed)
}

struct FileItem<'k> {
    key: &'k str,
    sop_class: String,
    sop_instance: String,
    transfer_syntax: String,
}

enum StoreError {
    File(String),
    Association(String),
}

enum ChunkEnd {
    Completed,
    Cancelled,
    Aborted(String),
}

struct Job<'a, P> {
    receiver: &'a Receiver,
    tls: Option<Arc<rustls::ClientConfig>>,
    data: &'a DicomData,
    cancel: &'a AtomicBool,
    events: &'a Sender<SendEvent>,
    prepare: P,
    total: usize,
    done: usize,
    message_id: u16,
}

/// Sends the files `keys` of `data` with C-STORE, one association per at most 128 presentation contexts, reporting
/// through `events` and ending with `SendEvent::Finished`. `prepare` runs on each dataset before it is encoded.
pub fn send_files(
    receiver: &Receiver,
    data: &DicomData,
    keys: &[String],
    cancel: &AtomicBool,
    events: &Sender<SendEvent>,
    prepare: impl Fn(&mut Dataset) -> Result<()>,
) {
    let tls = match tls_config(receiver) {
        Ok(tls) => tls,
        Err(e) => {
            let _ = events.send(SendEvent::Finished {
                cancelled: false,
                error: Some(format!("{e:#}")),
            });
            return;
        }
    };
    let mut job = Job {
        receiver,
        tls,
        data,
        cancel,
        events,
        prepare,
        total: keys.len(),
        done: 0,
        message_id: 0,
    };
    let mut items = Vec::new();
    for key in keys {
        match file_item(data, key) {
            Ok(item) => items.push(item),
            Err(e) => job.file_result(key, FileOutcome::Failed(e)),
        }
    }
    let pairs: Vec<(&str, &str)> = items
        .iter()
        .map(|item| (item.sop_class.as_str(), item.transfer_syntax.as_str()))
        .collect();
    let mut chunks = plan_associations(&pairs).into_iter();
    let (cancelled, error) = loop {
        let Some(chunk) = chunks.next() else { break (false, None) };
        if cancel.load(Ordering::Relaxed) {
            break (true, None);
        }
        let chunk: Vec<&FileItem> = chunk.into_iter().map(|index| &items[index]).collect();
        match job.send_chunk(&chunk) {
            Ok(ChunkEnd::Completed) => {}
            Ok(ChunkEnd::Cancelled) => break (true, None),
            Ok(ChunkEnd::Aborted(e)) => {
                for item in chunks.flatten().map(|index| &items[index]) {
                    job.file_result(item.key, FileOutcome::Failed("association aborted".to_string()));
                }
                break (false, Some(e));
            }
            Err(e) => break (false, Some(e)),
        }
    };
    let _ = events.send(SendEvent::Finished { cancelled, error });
}

impl<P: Fn(&mut Dataset) -> Result<()>> Job<'_, P> {
    fn file_result(&mut self, key: &str, outcome: FileOutcome) {
        self.done += 1;
        let _ = self.events.send(SendEvent::FileResult {
            key: key.to_string(),
            outcome,
        });
    }

    /// `Err` if no association could be established.
    fn send_chunk(&mut self, chunk: &[&FileItem]) -> Result<ChunkEnd, String> {
        let mut contexts: Vec<(&str, &str)> = Vec::new();
        for item in chunk {
            let pair = (item.sop_class.as_str(), item.transfer_syntax.as_str());
            if !contexts.contains(&pair) {
                contexts.push(pair);
            }
        }
        let mut options = options(self.receiver);
        for (sop_class, transfer_syntax) in &contexts {
            options = options.with_presentation_context(sop_class.to_string(), proposed_transfer_syntaxes(transfer_syntax));
        }
        let address = (self.receiver.host.as_str(), self.receiver.port());
        let error = |e| format!("{:#}", readable(e));
        match self.tls.clone() {
            None => Ok(self.store_all(options.establish(address).map_err(error)?, &contexts, chunk)),
            Some(tls) => {
                let assoc = with_tls(options, self.receiver, tls).establish_tls(address).map_err(error)?;
                Ok(self.store_all(assoc, &contexts, chunk))
            }
        }
    }

    fn store_all<S: Read + Write + CloseSocket>(
        &mut self,
        mut assoc: ClientAssociation<S>,
        contexts: &[(&str, &str)],
        chunk: &[&FileItem],
    ) -> ChunkEnd {
        for (index, item) in chunk.iter().enumerate() {
            if self.cancel.load(Ordering::Relaxed) {
                let _ = assoc.release();
                return ChunkEnd::Cancelled;
            }
            let _ = self.events.send(SendEvent::Progress {
                done: self.done,
                total: self.total,
                current: item.key.to_string(),
            });
            let context_index = contexts
                .iter()
                .position(|&pair| pair == (item.sop_class.as_str(), item.transfer_syntax.as_str()));
            // Context IDs are odd numbers assigned in the proposed order.
            let accepted = assoc
                .presentation_contexts()
                .iter()
                .find(|pc| Some(usize::from(pc.id / 2)) == context_index)
                .map(|pc| (pc.id, pc.transfer_syntax.clone()));
            match self.store_file(&mut assoc, item, accepted) {
                Ok(outcome) => self.file_result(item.key, outcome),
                Err(StoreError::File(e)) => self.file_result(item.key, FileOutcome::Failed(e)),
                Err(StoreError::Association(e)) => {
                    self.file_result(item.key, FileOutcome::Failed(e.clone()));
                    for item in &chunk[index + 1..] {
                        self.file_result(item.key, FileOutcome::Failed("association aborted".to_string()));
                    }
                    let _ = assoc.abort();
                    return ChunkEnd::Aborted(e);
                }
            }
        }
        let _ = assoc.release();
        ChunkEnd::Completed
    }

    fn store_file<S: Read + Write + CloseSocket>(
        &mut self,
        assoc: &mut ClientAssociation<S>,
        item: &FileItem,
        accepted: Option<(u8, String)>,
    ) -> Result<FileOutcome, StoreError> {
        let Some((pc_id, transfer_syntax)) = accepted else {
            return Err(StoreError::File(format!(
                "receiver rejected {} / {}",
                item.sop_class,
                transfer_syntax_name(&item.transfer_syntax)
            )));
        };
        let ts = TransferSyntaxRegistry
            .get(&transfer_syntax)
            .ok_or_else(|| StoreError::File(format!("unsupported transfer syntax {transfer_syntax}")))?;
        let mut dataset = self
            .data
            .full_dataset_checked(item.key)
            .map_err(|e| StoreError::File(format!("{e:#}")))?;
        (self.prepare)(&mut dataset).map_err(|e| StoreError::File(format!("{e:#}")))?;

        self.message_id = self.message_id.wrapping_add(1).max(1);
        let association_error = |e: anyhow::Error| StoreError::Association(format!("{e:#}"));
        let command = store_rq(self.message_id, &item.sop_class, &item.sop_instance).map_err(association_error)?;
        send_command(assoc, pc_id, command).map_err(association_error)?;
        let mut writer = assoc.send_pdata(pc_id);
        dataset
            .write_dataset_with_ts(RetryZeroWrites(&mut writer), ts)
            .context("cannot encode the data set")
            .and_then(|()| writer.finish().context("cannot send the data set"))
            .map_err(association_error)?;
        let response = receive_response(assoc).map_err(association_error)?;
        let status = response_status(&response).map_err(association_error)?;
        let comment = dicom::trimmed_string(&response, tags::ERROR_COMMENT);
        Ok(status_outcome(status, comment.as_deref()))
    }
}

/// Works around `PDataWriter::write` (dicom-ul 0.10.1, upstream issue #858) returning `Ok(0)` after sending a PDU when its buffer was exactly
/// full, which `write_all` treats as an error; the retry writes into the emptied buffer.
struct RetryZeroWrites<W>(W);

impl<W: Write> Write for RetryZeroWrites<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self.0.write(buf)? {
            0 if !buf.is_empty() => self.0.write(buf),
            written => Ok(written),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

fn options(receiver: &Receiver) -> ClientAssociationOptions<'_> {
    let timeout = receiver.timeout();
    let options = ClientAssociationOptions::new()
        .calling_ae_title(receiver.calling_ae_title())
        .called_ae_title(receiver.ae_title.as_str())
        .connection_timeout(timeout)
        .read_timeout(timeout)
        .write_timeout(timeout);
    match receiver.max_pdu {
        Some(max_pdu) => options.max_pdu_length(max_pdu),
        None => options,
    }
}

/// Built at the start of each job or echo, so changed certificate files take effect without a restart.
fn tls_config(receiver: &Receiver) -> Result<Option<Arc<rustls::ClientConfig>>> {
    match receiver.tls {
        TlsMode::Off => Ok(None),
        TlsMode::Tls | TlsMode::Mtls => receiver.tls_client_config().map(Some).context("TLS"),
    }
}

fn with_tls<'a>(
    options: ClientAssociationOptions<'a>,
    receiver: &Receiver,
    tls: Arc<rustls::ClientConfig>,
) -> ClientAssociationOptions<'a> {
    options.tls_config(tls).server_name(receiver.server_name())
}

fn readable(e: dicom_ul::association::Error) -> anyhow::Error {
    anyhow::Error::from(e)
}

fn file_item<'k>(data: &DicomData, key: &'k str) -> Result<FileItem<'k>, String> {
    let header = data.dataset(key).ok_or("file not loaded")?;
    let sop_class = dicom::trimmed_string(header, tags::SOP_CLASS_UID).filter(|uid| !uid.is_empty());
    let sop_instance = dicom::trimmed_string(header, tags::SOP_INSTANCE_UID).filter(|uid| !uid.is_empty());
    let (Some(sop_class), Some(sop_instance)) = (sop_class, sop_instance) else {
        return Err("no SOP Class/Instance UID".to_string());
    };
    Ok(FileItem {
        key,
        sop_class,
        sop_instance,
        transfer_syntax: trim_uid(header.meta().transfer_syntax()).to_string(),
    })
}

fn trim_uid(uid: &str) -> &str {
    uid.trim_end_matches(['\0', ' ']).trim_start()
}

/// The stored transfer syntax first; uncompressed data can also be re-encoded to Explicit or Implicit VR LE.
fn proposed_transfer_syntaxes(stored: &str) -> Vec<String> {
    let mut proposed = match TransferSyntaxRegistry.get(stored).map(|ts| ts.codec()) {
        Some(Codec::None) => vec![stored, EXPLICIT_VR_LE, IMPLICIT_VR_LE],
        Some(Codec::Dataset(_)) => vec![EXPLICIT_VR_LE, IMPLICIT_VR_LE],
        _ => vec![stored],
    };
    let mut seen = Vec::new();
    proposed.retain(|ts| {
        let new = !seen.contains(ts);
        seen.push(*ts);
        new
    });
    proposed.into_iter().map(str::to_string).collect()
}

/// Splits the files (given by their `(sop_class, transfer_syntax)` pairs, in order) into associations of at most 128
/// distinct pairs each; returns the file indices per association.
fn plan_associations(pairs: &[(&str, &str)]) -> Vec<Vec<usize>> {
    let mut chunks: Vec<Vec<usize>> = Vec::new();
    let mut contexts: Vec<(&str, &str)> = Vec::new();
    for (index, pair) in pairs.iter().enumerate() {
        if !contexts.contains(pair) {
            if contexts.len() == MAX_CONTEXTS_PER_ASSOCIATION {
                contexts.clear();
                chunks.push(Vec::new());
            }
            contexts.push(*pair);
        }
        match chunks.last_mut() {
            Some(chunk) => chunk.push(index),
            None => chunks.push(vec![index]),
        }
    }
    chunks
}

fn transfer_syntax_name(uid: &str) -> String {
    TransferSyntaxRegistry
        .get(uid)
        .map_or_else(|| uid.to_string(), |ts| ts.name().to_string())
}

fn ui(uid: &str) -> PrimitiveValue {
    let mut uid = uid.to_string();
    if uid.len() % 2 == 1 {
        uid.push('\0');
    }
    PrimitiveValue::from(uid)
}

fn encode_command(elements: Vec<DataElement<InMemDicomObject>>) -> Result<Vec<u8>> {
    let command = InMemDicomObject::command_from_element_iter(elements);
    let mut bytes = Vec::new();
    let ts = TransferSyntaxRegistry.get(IMPLICIT_VR_LE).context("no Implicit VR LE")?;
    command.write_dataset_with_ts(&mut bytes, ts)?;
    Ok(bytes)
}

fn store_rq(message_id: u16, sop_class: &str, sop_instance: &str) -> Result<Vec<u8>> {
    encode_command(vec![
        DataElement::new(tags::AFFECTED_SOP_CLASS_UID, VR::UI, ui(sop_class)),
        DataElement::new(tags::COMMAND_FIELD, VR::US, PrimitiveValue::from(C_STORE_RQ)),
        DataElement::new(tags::MESSAGE_ID, VR::US, PrimitiveValue::from(message_id)),
        DataElement::new(tags::PRIORITY, VR::US, PrimitiveValue::from(0u16)),
        DataElement::new(tags::COMMAND_DATA_SET_TYPE, VR::US, PrimitiveValue::from(DATA_SET_PRESENT)),
        DataElement::new(tags::AFFECTED_SOP_INSTANCE_UID, VR::UI, ui(sop_instance)),
    ])
}

fn echo_rq() -> Result<Vec<u8>> {
    encode_command(vec![
        DataElement::new(tags::AFFECTED_SOP_CLASS_UID, VR::UI, ui(uids::VERIFICATION)),
        DataElement::new(tags::COMMAND_FIELD, VR::US, PrimitiveValue::from(C_ECHO_RQ)),
        DataElement::new(tags::MESSAGE_ID, VR::US, PrimitiveValue::from(1u16)),
        DataElement::new(tags::COMMAND_DATA_SET_TYPE, VR::US, PrimitiveValue::from(NO_DATA_SET)),
    ])
}

fn send_command<S: Read + Write + CloseSocket>(assoc: &mut ClientAssociation<S>, pc_id: u8, command: Vec<u8>) -> Result<()> {
    let pdu = Pdu::PData {
        data: vec![PDataValue {
            presentation_context_id: pc_id,
            value_type: PDataValueType::Command,
            is_last: true,
            data: command,
        }],
    };
    assoc.send(&pdu).map_err(readable)
}

fn receive_response<S: Read + Write + CloseSocket>(assoc: &mut ClientAssociation<S>) -> Result<InMemDicomObject> {
    let mut bytes = Vec::new();
    loop {
        match assoc.receive().map_err(readable)? {
            Pdu::PData { data } => {
                for value in data.into_iter().filter(|value| value.value_type == PDataValueType::Command) {
                    bytes.extend(value.data);
                    if value.is_last {
                        let ts = TransferSyntaxRegistry.get(IMPLICIT_VR_LE).context("no Implicit VR LE")?;
                        return Ok(InMemDicomObject::read_dataset_with_ts(bytes.as_slice(), ts)?);
                    }
                }
            }
            Pdu::AbortRQ { .. } => bail!("association aborted by the receiver"),
            pdu => bail!("unexpected response {}", pdu.short_description()),
        }
    }
}

fn response_status(response: &InMemDicomObject) -> Result<u16> {
    Ok(response.element(tags::STATUS)?.to_int::<u16>()?)
}

fn status_outcome(status: u16, comment: Option<&str>) -> FileOutcome {
    let comment = comment.filter(|c| !c.is_empty()).map(|c| format!(": {c}")).unwrap_or_default();
    let warning = match status {
        0x0000 => return FileOutcome::Ok,
        0x0001 => Some("warning"),
        0xB000 => Some("coercion of data elements"),
        0xB006 => Some("elements discarded"),
        0xB007 => Some("data set does not match SOP class"),
        _ => None,
    };
    if let Some(warning) = warning {
        return FileOutcome::Warning(format!("0x{status:04X} {warning}{comment}"));
    }
    let failure = match status {
        0xA700..=0xA7FF => "out of resources",
        0xA900..=0xA9FF => "data set does not match SOP class",
        0xC000..=0xCFFF => "cannot understand",
        0x0122 => "SOP class not supported",
        0x0124 => "not authorized",
        0x0211 => "unrecognized operation",
        _ => "failed",
    };
    FileOutcome::Failed(format!("0x{status:04X} {failure}{comment}"))
}

#[cfg(test)]
pub(crate) mod test_scp {
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use dicom_core::{DataElement, PrimitiveValue, VR};
    use dicom_dictionary_std::tags;
    use dicom_encoding::TransferSyntaxIndex;
    use dicom_object::InMemDicomObject;
    use dicom_transfer_syntax_registry::TransferSyntaxRegistry;
    use dicom_ul::association::CloseSocket;
    use dicom_ul::pdu::{PDataValue, PDataValueType};
    use dicom_ul::{Pdu, ServerAssociation, ServerAssociationOptions};

    use super::{IMPLICIT_VR_LE, encode_command, ui};
    use crate::receivers::Receiver;

    #[derive(Debug, Clone)]
    pub struct Stored {
        pub sop_instance_uid: String,
        pub transfer_syntax: String,
        pub data: Vec<u8>,
    }

    #[derive(Debug, Default, Clone)]
    pub struct ScpConfig {
        /// Empty accepts any SOP class.
        pub abstract_syntaxes: Vec<String>,
        /// Empty accepts any supported transfer syntax.
        pub transfer_syntaxes: Vec<String>,
        /// Status replied per SOP Instance UID, else 0x0000.
        pub statuses: HashMap<String, u16>,
        /// Serves TLS instead of plain TCP.
        pub tls: Option<Arc<rustls::ServerConfig>>,
    }

    pub struct TestScp {
        pub port: u16,
        pub stored: Arc<Mutex<Vec<Stored>>>,
        pub releases: Arc<AtomicUsize>,
        pub associations: Arc<AtomicUsize>,
    }

    impl TestScp {
        pub fn receiver(&self) -> Receiver {
            Receiver {
                name: "Test".to_string(),
                ae_title: "TEST-SCP".to_string(),
                host: "127.0.0.1".to_string(),
                port: u32::from(self.port),
                timeout_secs: Some(5),
                ..Default::default()
            }
        }

        pub fn stored(&self) -> Vec<Stored> {
            self.stored.lock().unwrap().clone()
        }

        /// The SCP thread counts a release after answering it, so the client may return before the count is updated.
        pub fn wait_for_releases(&self, expected: usize) -> usize {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let releases = self.releases.load(std::sync::atomic::Ordering::SeqCst);
                if releases >= expected || std::time::Instant::now() > deadline {
                    return releases;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }

    /// Serves associations on 127.0.0.1 in a background thread until the test process ends.
    pub fn spawn(config: ScpConfig) -> TestScp {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let scp = TestScp {
            port: listener.local_addr().unwrap().port(),
            stored: Arc::default(),
            releases: Arc::default(),
            associations: Arc::default(),
        };
        let (stored, releases, associations) = (scp.stored.clone(), scp.releases.clone(), scp.associations.clone());
        std::thread::spawn(move || {
            let mut options = ServerAssociationOptions::new()
                .accept_any()
                .ae_title("TEST-SCP")
                .promiscuous(config.abstract_syntaxes.is_empty());
            for abstract_syntax in &config.abstract_syntaxes {
                options = options.with_abstract_syntax(abstract_syntax.clone());
            }
            for transfer_syntax in &config.transfer_syntaxes {
                options = options.with_transfer_syntax(transfer_syntax.clone());
            }
            if let Some(tls) = &config.tls {
                options = options.tls_config(tls.clone());
            }
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let released = match &config.tls {
                    None => match options.establish(stream) {
                        Ok(assoc) => {
                            associations.fetch_add(1, Ordering::SeqCst);
                            serve(assoc, &config.statuses, &stored)
                        }
                        Err(_) => continue,
                    },
                    Some(_) => match options.establish_tls(stream) {
                        Ok(assoc) => {
                            associations.fetch_add(1, Ordering::SeqCst);
                            serve(assoc, &config.statuses, &stored)
                        }
                        Err(_) => continue,
                    },
                };
                if released {
                    releases.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        scp
    }

    fn parse_command(bytes: &[u8]) -> InMemDicomObject {
        InMemDicomObject::read_dataset_with_ts(bytes, TransferSyntaxRegistry.get(IMPLICIT_VR_LE).unwrap()).unwrap()
    }

    fn string(obj: &InMemDicomObject, tag: dicom_core::Tag) -> String {
        obj.element(tag)
            .unwrap()
            .to_str()
            .unwrap()
            .trim_end_matches(['\0', ' '])
            .to_string()
    }

    /// Returns whether the association ended with a release.
    fn serve<S: Read + Write + CloseSocket>(
        mut assoc: ServerAssociation<S>,
        statuses: &HashMap<String, u16>,
        stored: &Mutex<Vec<Stored>>,
    ) -> bool {
        let mut command = Vec::new();
        let mut data = Vec::new();
        let mut pending_store: Option<(u8, InMemDicomObject)> = None;
        loop {
            match assoc.receive() {
                Ok(Pdu::PData { data: values }) => {
                    for value in values {
                        let pc_id = value.presentation_context_id;
                        let request = match value.value_type {
                            PDataValueType::Command => {
                                command.extend(value.data);
                                if !value.is_last {
                                    continue;
                                }
                                let request = parse_command(&std::mem::take(&mut command));
                                if request.element(tags::COMMAND_FIELD).unwrap().to_int::<u16>().unwrap() == 0x0001 {
                                    pending_store = Some((pc_id, request));
                                    continue;
                                }
                                request
                            }
                            PDataValueType::Data => {
                                data.extend(value.data);
                                match pending_store.take() {
                                    Some((_, request)) if value.is_last => request,
                                    other => {
                                        pending_store = other;
                                        continue;
                                    }
                                }
                            }
                        };
                        let dataset = std::mem::take(&mut data);
                        if respond(&mut assoc, pc_id, &request, dataset, statuses, stored).is_err() {
                            return false;
                        }
                    }
                }
                Ok(Pdu::ReleaseRQ) => {
                    let _ = assoc.send(&Pdu::ReleaseRP);
                    return true;
                }
                _ => return false,
            }
        }
    }

    fn respond<S: Read + Write + CloseSocket>(
        assoc: &mut ServerAssociation<S>,
        pc_id: u8,
        request: &InMemDicomObject,
        dataset: Vec<u8>,
        statuses: &HashMap<String, u16>,
        stored: &Mutex<Vec<Stored>>,
    ) -> Result<(), dicom_ul::association::Error> {
        let field = request.element(tags::COMMAND_FIELD).unwrap().to_int::<u16>().unwrap();
        let message_id = request.element(tags::MESSAGE_ID).unwrap().to_int::<u16>().unwrap();
        let mut response = vec![
            DataElement::new(
                tags::AFFECTED_SOP_CLASS_UID,
                VR::UI,
                ui(&string(request, tags::AFFECTED_SOP_CLASS_UID)),
            ),
            DataElement::new(tags::COMMAND_FIELD, VR::US, PrimitiveValue::from(field | 0x8000)),
            DataElement::new(tags::MESSAGE_ID_BEING_RESPONDED_TO, VR::US, PrimitiveValue::from(message_id)),
            DataElement::new(tags::COMMAND_DATA_SET_TYPE, VR::US, PrimitiveValue::from(0x0101u16)),
        ];
        let mut status = 0u16;
        if field == 0x0001 {
            let sop_instance = string(request, tags::AFFECTED_SOP_INSTANCE_UID);
            status = statuses.get(&sop_instance).copied().unwrap_or_default();
            let transfer_syntax = assoc
                .presentation_contexts()
                .iter()
                .find(|pc| pc.id == pc_id)
                .map(|pc| pc.transfer_syntax.clone())
                .unwrap_or_default();
            response.push(DataElement::new(tags::AFFECTED_SOP_INSTANCE_UID, VR::UI, ui(&sop_instance)));
            stored.lock().unwrap().push(Stored {
                sop_instance_uid: sop_instance,
                transfer_syntax,
                data: dataset,
            });
        }
        response.push(DataElement::new(tags::STATUS, VR::US, PrimitiveValue::from(status)));
        if (0xA000..0xB000).contains(&status) {
            response.push(DataElement::new(tags::ERROR_COMMENT, VR::LO, PrimitiveValue::from("test failure")));
        }
        assoc.send(&Pdu::PData {
            data: vec![PDataValue {
                presentation_context_id: pc_id,
                value_type: PDataValueType::Command,
                is_last: true,
                data: encode_command(response).unwrap(),
            }],
        })
    }
}

/// CA, server (SAN 127.0.0.1 + localhost) and client certificates generated once per test run into a temp dir, so no
/// key material is checked in.
#[cfg(test)]
pub(crate) mod test_certs {
    use std::fs;
    use std::net::{IpAddr, Ipv4Addr};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, OnceLock};

    use rcgen::{BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, SanType};
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};

    static DIR: OnceLock<PathBuf> = OnceLock::new();

    /// Contains `ca.pem`, `server.pem`/`server.key.pem`, `client.pem`/`client.key.pem` and an unrelated `other-ca.pem`.
    pub fn dir() -> &'static Path {
        DIR.get_or_init(|| {
            let dir = std::env::temp_dir().join(format!("dcmtagger-test-certs-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let ca = new_ca("dcmtagger test CA");
            write(&dir, "ca", &ca.0);
            write(&dir, "other-ca", &new_ca("unrelated test CA").0);
            write(
                &dir,
                "server",
                &new_leaf("dcmtagger test server", ExtendedKeyUsagePurpose::ServerAuth, &ca.1),
            );
            write(
                &dir,
                "client",
                &new_leaf("dcmtagger test client", ExtendedKeyUsagePurpose::ClientAuth, &ca.1),
            );
            dir
        })
    }

    pub fn path(name: &str) -> String {
        dir().join(name).display().to_string()
    }

    fn write(dir: &Path, name: &str, (cert, key): &(String, String)) {
        fs::write(dir.join(format!("{name}.pem")), cert).unwrap();
        if !key.is_empty() {
            fs::write(dir.join(format!("{name}.key.pem")), key).unwrap();
        }
    }

    fn new_ca(name: &str) -> ((String, String), Issuer<'static, KeyPair>) {
        let mut params = CertificateParams::default();
        params.distinguished_name.push(DnType::CommonName, name);
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        let key = KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        ((cert.pem(), String::new()), Issuer::new(params, key))
    }

    fn new_leaf(name: &str, usage: ExtendedKeyUsagePurpose, issuer: &Issuer<'static, KeyPair>) -> (String, String) {
        let mut params = CertificateParams::default();
        params.distinguished_name.push(DnType::CommonName, name);
        params.subject_alt_names = vec![
            SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            SanType::DnsName("localhost".try_into().unwrap()),
        ];
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![usage];
        params.use_authority_key_identifier_extension = true;
        let key = KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, issuer).unwrap();
        (cert.pem(), key.serialize_pem())
    }

    /// Server side of the test SCP; `client_auth` requires a client certificate signed by the test CA (mTLS).
    pub fn server_config(client_auth: bool) -> Arc<rustls::ServerConfig> {
        let dir = dir();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let builder = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap();
        let builder = if client_auth {
            let mut roots = rustls::RootCertStore::empty();
            roots.add(CertificateDer::from_pem_file(dir.join("ca.pem")).unwrap()).unwrap();
            let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
                .build()
                .unwrap();
            builder.with_client_cert_verifier(verifier)
        } else {
            builder.with_no_client_auth()
        };
        let cert = CertificateDer::from_pem_file(dir.join("server.pem")).unwrap();
        let key = PrivateKeyDer::from_pem_file(dir.join("server.key.pem")).unwrap();
        Arc::new(builder.with_single_cert(vec![cert], key).unwrap())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;

    use dicom_core::header::Header;

    use super::test_scp::{self, ScpConfig};
    use super::*;
    use crate::dicom::TagSource;

    const KEYS: [&str; 2] = ["test.dcm", "test2.dcm"];

    fn keys() -> Vec<String> {
        KEYS.iter().map(|key| key.to_string()).collect()
    }

    fn testdata() -> DicomData {
        DicomData::load(Path::new("testdata"), None).unwrap()
    }

    fn header_string(data: &DicomData, key: &str, tag: dicom_core::Tag) -> String {
        dicom::trimmed_string(data.dataset(key).unwrap(), tag).unwrap()
    }

    fn run(receiver: &Receiver, data: &DicomData, keys: &[String], prepare: impl Fn(&mut Dataset) -> Result<()>) -> Vec<SendEvent> {
        let cancel = AtomicBool::new(false);
        let (tx, rx) = mpsc::channel();
        send_files(receiver, data, keys, &cancel, &tx, prepare);
        drop(tx);
        rx.iter().collect()
    }

    fn results(events: &[SendEvent]) -> Vec<(String, FileOutcome)> {
        events
            .iter()
            .filter_map(|event| match event {
                SendEvent::FileResult { key, outcome } => Some((key.clone(), outcome.clone())),
                _ => None,
            })
            .collect()
    }

    fn finished(events: &[SendEvent]) -> (bool, Option<String>) {
        match events.last() {
            Some(SendEvent::Finished { cancelled, error }) => (*cancelled, error.clone()),
            other => panic!("last event is not Finished: {other:?}"),
        }
    }

    fn parse_stored(stored: &test_scp::Stored) -> InMemDicomObject {
        let ts = TransferSyntaxRegistry.get(&stored.transfer_syntax).unwrap();
        InMemDicomObject::read_dataset_with_ts(stored.data.as_slice(), ts).unwrap()
    }

    fn pixel_data_len(obj: &InMemDicomObject) -> usize {
        obj.element(tags::PIXEL_DATA).unwrap().to_bytes().unwrap().len()
    }

    fn temp_copy_of_testdata(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dcmtagger-dimse-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for key in KEYS {
            fs::copy(Path::new("testdata").join(key), dir.join(key)).unwrap();
        }
        dir
    }

    #[test]
    fn echo_succeeds() {
        let scp = test_scp::spawn(ScpConfig::default());
        echo(&scp.receiver()).unwrap();
    }

    #[test]
    fn echo_to_a_closed_port_fails_quickly() {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut receiver = test_scp::spawn(ScpConfig::default()).receiver();
        receiver.port = u32::from(port);
        let start = Instant::now();
        let error = echo(&receiver).unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(format!("{error:#}").contains("connect"), "{error:#}");
    }

    #[test]
    fn sends_full_datasets_with_the_stored_transfer_syntax() {
        let scp = test_scp::spawn(ScpConfig::default());
        let data = testdata();
        let events = run(&scp.receiver(), &data, &keys(), |_| Ok(()));
        assert_eq!(results(&events), KEYS.map(|key| (key.to_string(), FileOutcome::Ok)));
        assert_eq!(finished(&events), (false, None));
        assert!(matches!(&events[0], SendEvent::Progress { done: 0, total: 2, current } if current == "test.dcm"));

        let stored = scp.stored();
        assert_eq!(stored.len(), 2);
        for (stored, key) in stored.iter().zip(KEYS) {
            assert_eq!(stored.transfer_syntax, EXPLICIT_VR_LE);
            assert_eq!(stored.sop_instance_uid, header_string(&data, key, tags::SOP_INSTANCE_UID));
            let received = parse_stored(stored);
            for elem in data.dataset(key).unwrap().iter() {
                assert_eq!(received.element(elem.tag()).unwrap().value(), elem.value(), "{key} {}", elem.tag());
            }
            let on_disk = crate::file_open::open_file(Path::new("testdata").join(key)).unwrap();
            assert_eq!(pixel_data_len(&received), pixel_data_len(&on_disk));
        }
        assert_eq!(scp.wait_for_releases(1), 1);
    }

    #[test]
    fn edited_header_is_sent_without_saving() {
        let scp = test_scp::spawn(ScpConfig::default());
        let mut data = testdata();
        let source = TagSource {
            tag: tags::PATIENT_NAME,
            filename: "test2.dcm".into(),
        };
        data.dicom_obj_for_source_mut(&source).unwrap().put(DataElement::new(
            tags::PATIENT_NAME,
            VR::PN,
            PrimitiveValue::from("Edited^Name"),
        ));
        let events = run(&scp.receiver(), &data, &keys(), |_| Ok(()));
        assert_eq!(finished(&events), (false, None));
        let names: Vec<String> = scp
            .stored()
            .iter()
            .map(|stored| dicom::trimmed_string(&parse_stored(stored), tags::PATIENT_NAME).unwrap())
            .collect();
        assert_eq!(names[1], "Edited^Name");
        assert_ne!(names[0], "Edited^Name");
    }

    #[test]
    fn explicit_input_is_re_encoded_for_an_implicit_only_receiver() {
        let scp = test_scp::spawn(ScpConfig {
            transfer_syntaxes: vec![IMPLICIT_VR_LE.to_string()],
            ..Default::default()
        });
        let data = testdata();
        let events = run(&scp.receiver(), &data, &keys()[..1], |_| Ok(()));
        assert_eq!(results(&events), [("test.dcm".to_string(), FileOutcome::Ok)]);
        let stored = scp.stored();
        assert_eq!(stored[0].transfer_syntax, IMPLICIT_VR_LE);
        let received = parse_stored(&stored[0]);
        for tag in [tags::PATIENT_NAME, tags::SOP_INSTANCE_UID, tags::ROWS, tags::COLUMNS] {
            assert_eq!(
                received.element(tag).unwrap().to_str().unwrap(),
                data.dataset("test.dcm").unwrap().element(tag).unwrap().to_str().unwrap()
            );
        }
        let on_disk = crate::file_open::open_file("testdata/test.dcm").unwrap();
        assert_eq!(pixel_data_len(&received), pixel_data_len(&on_disk));
    }

    #[test]
    fn rejected_sop_class_fails_only_that_file() {
        let data = testdata();
        let sop_class = header_string(&data, "test.dcm", tags::SOP_CLASS_UID);
        let mut data = data;
        let source = TagSource {
            tag: tags::SOP_CLASS_UID,
            filename: "test2.dcm".into(),
        };
        data.dicom_obj_for_source_mut(&source)
            .unwrap()
            .put(DataElement::new(tags::SOP_CLASS_UID, VR::UI, ui("1.2.3.4")));
        let scp = test_scp::spawn(ScpConfig {
            abstract_syntaxes: vec![sop_class],
            ..Default::default()
        });
        let events = run(&scp.receiver(), &data, &keys(), |_| Ok(()));
        assert_eq!(
            results(&events),
            [
                ("test.dcm".to_string(), FileOutcome::Ok),
                (
                    "test2.dcm".to_string(),
                    FileOutcome::Failed("receiver rejected 1.2.3.4 / Explicit VR Little Endian".to_string())
                ),
            ]
        );
        assert_eq!(scp.stored().len(), 1);
    }

    #[test]
    fn statuses_map_to_warnings_and_failures_without_stopping() {
        let data = testdata();
        let statuses = HashMap::from([
            (header_string(&data, "test.dcm", tags::SOP_INSTANCE_UID), 0xA700),
            (header_string(&data, "test2.dcm", tags::SOP_INSTANCE_UID), 0xB000),
        ]);
        let scp = test_scp::spawn(ScpConfig {
            statuses,
            ..Default::default()
        });
        let events = run(&scp.receiver(), &data, &keys(), |_| Ok(()));
        assert_eq!(
            results(&events),
            [
                (
                    "test.dcm".to_string(),
                    FileOutcome::Failed("0xA700 out of resources: test failure".to_string())
                ),
                (
                    "test2.dcm".to_string(),
                    FileOutcome::Warning("0xB000 coercion of data elements".to_string())
                ),
            ]
        );
        assert_eq!(finished(&events), (false, None));
    }

    #[test]
    fn status_outcomes() {
        assert_eq!(status_outcome(0, Some("ignored")), FileOutcome::Ok);
        assert_eq!(status_outcome(0x0001, None), FileOutcome::Warning("0x0001 warning".to_string()));
        assert_eq!(
            status_outcome(0xB007, None),
            FileOutcome::Warning("0xB007 data set does not match SOP class".to_string())
        );
        assert_eq!(
            status_outcome(0xA900, Some("")),
            FileOutcome::Failed("0xA900 data set does not match SOP class".to_string())
        );
        assert_eq!(
            status_outcome(0xC123, Some("bad")),
            FileOutcome::Failed("0xC123 cannot understand: bad".to_string())
        );
        assert_eq!(status_outcome(0x0110, None), FileOutcome::Failed("0x0110 failed".to_string()));
    }

    #[test]
    fn cancel_stops_before_the_next_file_and_releases() {
        let scp = test_scp::spawn(ScpConfig::default());
        let data = testdata();
        let cancel = AtomicBool::new(false);
        let (tx, rx) = mpsc::channel();
        send_files(&scp.receiver(), &data, &keys(), &cancel, &tx, |_| {
            cancel.store(true, Ordering::Relaxed);
            Ok(())
        });
        drop(tx);
        let events: Vec<SendEvent> = rx.iter().collect();
        assert_eq!(results(&events), [("test.dcm".to_string(), FileOutcome::Ok)]);
        assert_eq!(finished(&events), (true, None));
        assert_eq!(scp.stored().len(), 1);
        assert_eq!(scp.wait_for_releases(1), 1);
    }

    #[test]
    fn file_changed_on_disk_fails() {
        let dir = temp_copy_of_testdata("changed");
        let data = DicomData::load(&dir, None).unwrap();
        let mut bytes = fs::read(dir.join("test.dcm")).unwrap();
        bytes.extend([0, 0]);
        fs::write(dir.join("test.dcm"), bytes).unwrap();

        let scp = test_scp::spawn(ScpConfig::default());
        let events = run(&scp.receiver(), &data, &keys(), |_| Ok(()));
        assert_eq!(
            results(&events),
            [
                (
                    "test.dcm".to_string(),
                    FileOutcome::Failed("changed on disk since loading".to_string())
                ),
                ("test2.dcm".to_string(), FileOutcome::Ok),
            ]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn file_without_sop_uids_fails_before_connecting() {
        let mut data = testdata();
        let source = TagSource {
            tag: tags::SOP_INSTANCE_UID,
            filename: "test.dcm".into(),
        };
        data.dicom_obj_for_source_mut(&source)
            .unwrap()
            .remove_element(tags::SOP_INSTANCE_UID);
        let scp = test_scp::spawn(ScpConfig::default());
        let events = run(&scp.receiver(), &data, &keys(), |_| Ok(()));
        assert_eq!(
            results(&events),
            [
                ("test.dcm".to_string(), FileOutcome::Failed("no SOP Class/Instance UID".to_string())),
                ("test2.dcm".to_string(), FileOutcome::Ok),
            ]
        );
    }

    #[test]
    fn connection_failure_ends_the_job_with_an_error() {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut receiver = test_scp::spawn(ScpConfig::default()).receiver();
        receiver.port = u32::from(port);
        let events = run(&receiver, &testdata(), &keys(), |_| Ok(()));
        assert!(results(&events).is_empty());
        let (cancelled, error) = finished(&events);
        assert!(!cancelled);
        assert!(error.unwrap().contains("connect"));
    }

    #[test]
    fn more_than_128_contexts_are_split_into_several_associations() {
        let classes: Vec<String> = (0..300).map(|i| format!("1.2.3.{}", i % 200)).collect();
        let pairs: Vec<(&str, &str)> = classes.iter().map(|class| (class.as_str(), EXPLICIT_VR_LE)).collect();
        let chunks = plan_associations(&pairs);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks.concat(), (0..300).collect::<Vec<_>>());
        for chunk in &chunks {
            let mut distinct: Vec<&(&str, &str)> = chunk.iter().map(|&index| &pairs[index]).collect();
            distinct.sort();
            distinct.dedup();
            assert!(distinct.len() <= MAX_CONTEXTS_PER_ASSOCIATION);
        }
        assert_eq!(chunks[0].len(), 128);
        assert!(plan_associations(&[]).is_empty());
        assert_eq!(plan_associations(&pairs[..3]), [vec![0, 1, 2]]);
    }

    #[test]
    fn proposed_transfer_syntaxes_depend_on_the_stored_one() {
        assert_eq!(proposed_transfer_syntaxes(EXPLICIT_VR_LE), [EXPLICIT_VR_LE, IMPLICIT_VR_LE]);
        assert_eq!(proposed_transfer_syntaxes(IMPLICIT_VR_LE), [IMPLICIT_VR_LE, EXPLICIT_VR_LE]);
        assert_eq!(
            proposed_transfer_syntaxes("1.2.840.10008.1.2.2"),
            ["1.2.840.10008.1.2.2", EXPLICIT_VR_LE, IMPLICIT_VR_LE]
        );
        assert_eq!(
            proposed_transfer_syntaxes("1.2.840.10008.1.2.1.99"),
            [EXPLICIT_VR_LE, IMPLICIT_VR_LE]
        );
        assert_eq!(proposed_transfer_syntaxes("1.2.840.10008.1.2.4.50"), ["1.2.840.10008.1.2.4.50"]);
        assert_eq!(proposed_transfer_syntaxes("1.2.3"), ["1.2.3"]);
    }

    fn tls_scp(client_auth: bool) -> test_scp::TestScp {
        test_scp::spawn(ScpConfig {
            tls: Some(test_certs::server_config(client_auth)),
            ..Default::default()
        })
    }

    fn tls_receiver(scp: &test_scp::TestScp, tls: TlsMode) -> Receiver {
        Receiver {
            tls,
            ca: Some(test_certs::path("ca.pem")),
            cert: (tls == TlsMode::Mtls).then(|| test_certs::path("client.pem")),
            key: (tls == TlsMode::Mtls).then(|| test_certs::path("client.key.pem")),
            ..scp.receiver()
        }
    }

    #[test]
    fn tls_echo_and_store_succeed() {
        let scp = tls_scp(false);
        let receiver = tls_receiver(&scp, TlsMode::Tls);
        assert_eq!(receiver.validate(), Ok(()));
        echo(&receiver).unwrap();
        let events = run(&receiver, &testdata(), &keys(), |_| Ok(()));
        assert_eq!(finished(&events), (false, None));
        assert!(results(&events).iter().all(|(_, outcome)| *outcome == FileOutcome::Ok), "{events:?}");
        assert_eq!(scp.stored().len(), 2);
        assert_eq!(scp.wait_for_releases(2), 2);
    }

    #[test]
    fn mtls_echo_and_store_succeed() {
        let scp = tls_scp(true);
        let receiver = tls_receiver(&scp, TlsMode::Mtls);
        assert_eq!(receiver.validate(), Ok(()));
        echo(&receiver).unwrap();
        let events = run(&receiver, &testdata(), &keys(), |_| Ok(()));
        assert_eq!(finished(&events), (false, None));
        assert_eq!(scp.stored().len(), 2);
    }

    #[test]
    fn mtls_server_rejects_a_client_without_certificate() {
        let scp = tls_scp(true);
        let receiver = tls_receiver(&scp, TlsMode::Tls);
        assert!(echo(&receiver).is_err());
        let events = run(&receiver, &testdata(), &keys(), |_| Ok(()));
        assert!(finished(&events).1.is_some(), "{events:?}");
        assert!(scp.stored().is_empty());
    }

    #[test]
    fn unknown_ca_fails_the_handshake() {
        let scp = tls_scp(false);
        let receiver = Receiver {
            ca: Some(test_certs::path("other-ca.pem")),
            ..tls_receiver(&scp, TlsMode::Tls)
        };
        let error = format!("{:#}", echo(&receiver).unwrap_err());
        assert!(error.contains("UnknownIssuer"), "{error}");
        assert_eq!(scp.associations.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn server_name_mismatch_fails_the_handshake() {
        let scp = tls_scp(false);
        let receiver = Receiver {
            server_name: Some("pacs.example.org".to_string()),
            ..tls_receiver(&scp, TlsMode::Tls)
        };
        let error = format!("{:#}", echo(&receiver).unwrap_err());
        assert!(error.contains("certificate not valid for name \"pacs.example.org\""), "{error}");
        let receiver = Receiver {
            server_name: Some("localhost".to_string()),
            ..receiver
        };
        echo(&receiver).unwrap();
    }

    #[test]
    fn unreadable_tls_files_end_the_job_before_connecting() {
        let scp = tls_scp(false);
        let receiver = Receiver {
            ca: Some(test_certs::path("missing.pem")),
            ..tls_receiver(&scp, TlsMode::Tls)
        };
        let events = run(&receiver, &testdata(), &keys(), |_| Ok(()));
        let error = finished(&events).1.unwrap();
        assert!(error.starts_with("TLS: CA file "), "{error}");
        assert!(results(&events).is_empty());
        let receiver = Receiver {
            key: Some(test_certs::path("client.pem")),
            ..tls_receiver(&scp, TlsMode::Mtls)
        };
        let error = format!("{:#}", echo(&receiver).unwrap_err());
        assert!(error.contains("no usable unencrypted private key"), "{error}");
        assert_eq!(scp.associations.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}

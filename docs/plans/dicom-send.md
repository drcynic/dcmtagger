# Send datasets to DICOM receivers (C-STORE SCU, TLS / mTLS)

Goal: dcmtagger sends loaded files to DICOM storage SCPs, such as storescp, Orthanc or a PACS, using C-STORE. Users manage several receivers, each with an AE title, host, port and optional calling AE, and choose plain TCP, TLS or mutual TLS. Sending runs in a background thread. It shows progress and the result for each file without blocking the UI, and it can be cancelled. A C-ECHO tests whether a receiver can be reached. It sends what the user sees: the header in memory, edited or not, plus the pixel data from disk.

## Current state

- There is no networking code. The dependencies are the `dicom-*` 0.8 crates (core, object, encoding, dictionary-std, transfer-syntax-registry). There is no `dicom-ul`, `serde`, `toml` or `rustls`.
- `DicomData` holds headers only: everything before PixelData, in `Arc<FileDicomObject<InMemDicomObject>>`. `DicomData::full_dataset(key)` builds a complete object: header from memory, PixelData and later elements read from disk. **Sending must always use `full_dataset`.** A header alone has no pixel data.
- `DicomData: Clone` is cheap because it shares the `Arc` headers. The prebuild thread already uses a clone as a snapshot (`Prebuild::start` in `src/app.rs`, with an `mpsc` channel polled in `App::run` through `receive_prebuilt_trees`). Sending follows the same pattern.
- `DicomData::save_file` refuses a file whose `file_stamps` (mtime + size) changed on disk since loading. `full_dataset` does not check this.
- `App::run` polls events with `IDLE_POLL_TIMEOUT` = 100 ms. That is often enough to refresh progress.
- Popups are `Mode` variants (`Help`, `Edit`). The image placement is hidden while one is open (`src/app.rs` ~1568, `matches!(self.mode, Mode::Help(_) | Mode::Edit(_))`).
- The status line (`App::info/warn/error`) is cleared on the next key press in browse mode. Persistent indicators sit in the title instead, as `app_title` does with "● N modified".
- The `s` key is free in both browse and image mode.
- What is in `~/.cargo/registry`. I had no network, so this is only what is cached:
  - Only `dicom-ul-0.10.0` is cached. Its features are `sync-tls = ["dep:rustls"]`, `tls = ["sync-tls"]`, `async`, `async-tls` and `full`. It depends on `dicom-encoding 0.10` and `dicom-transfer-syntax-registry 0.10` (no default features), and on `rustls 0.23` with `default-features = false` (`std`, `tls12`, `logging`). That means **no crypto provider is enabled**.
  - Also cached: `rustls 0.23.x`, `ring 0.17.14`, `aws-lc-rs`, `rustls-pki-types 1.14/1.15` (has `pem::PemObject`), `serde 1.0.2xx`, `serde_derive`, `toml 1.x`, `toml_edit 0.25`, `dirs 7`, `tempfile 3`.
  - Not cached: `rcgen`, `rustls-cert-gen`, `dicom-storescu`.
- Assumption to check with `cargo info dicom-ul@0.8`: `dicom-ul` 0.8 has no TLS support. I believe TLS arrived in 0.9.
- Sync API of `dicom-ul` 0.10 (checked in the source):
  - `ClientAssociationOptions::new().calling_ae_title().called_ae_title().with_presentation_context(abstract, Vec<ts>).max_pdu_length().connection_timeout().read_timeout().write_timeout()`
  - `.establish((host, port))` for plain TCP, or `.tls_config(Arc<rustls::ClientConfig>).server_name(..).establish_tls(addr)` for TLS.
  - `ClientAssociation::{presentation_contexts(), send(&Pdu), receive(), send_pdata(pc_id) -> PDataWriter (impl Write, finish()), receive_pdata(), release(), abort()}`.
  - Since 0.9.1 `release()` is **not** called on drop. Call it explicitly.
  - Server side: `ServerAssociationOptions::new().accept_any()/.ae_title().with_abstract_syntax().with_transfer_syntax().promiscuous().tls_config(ServerConfig).establish(TcpStream)/establish_tls(..)`.
  - `dicom-ul` has no DIMSE command helpers. Command sets are built with `dicom-object`: `InMemDicomObject::command_from_element_iter` (computes CommandGroupLength) and `write_dataset_with_ts`, both available in 0.8.2.

## Design

### Dependencies (Cargo.toml)

```toml
dicom-ul = { version = "0.10", features = ["sync-tls"] }   # phase 1 may start without the feature
rustls = { version = "0.23", default-features = false, features = ["ring", "std", "tls12", "logging"] }  # phase 3
serde = { version = "1", features = ["derive"] }
toml = "1"           # parse + serialize the config file
[dev-dependencies]
rcgen = "0.14"       # phase 3 tests only (needs network on first fetch)
```

- **Mixing versions.** `dicom-ul` 0.10 pulls in a second copy of `dicom-encoding`, `dicom-core` and `dicom-transfer-syntax-registry` at 0.10, next to the 0.8 stack. This works because the boundary is only UID strings and `Vec<u8>`/`Write`:
  - Datasets are encoded with `dicom-object` 0.8 into the `PDataWriter`.
  - Transfer syntaxes are passed as UID strings.
  - No 0.10 types cross into app code.
  - Upgrading the whole stack to 0.10 is a separate task (see Open questions).
- **Crypto provider.** Use `ring`. It needs only a C compiler; `aws-lc-rs` may need cmake. Build the client config explicitly with `ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider())).with_safe_default_protocol_versions()`. That way there is no dependency on a process-wide default provider.
- **Config directory.** No `dirs` crate. Use `std::env::home_dir()`, which is no longer deprecated in 1.86+.

### New modules

- `src/receivers.rs`: `Receiver` and `ReceiverConfig` (serde), load/validate/save, building the TLS `ClientConfig`.
- `src/dimse.rs`: pure network logic with no ratatui. It contains `echo(&Receiver)`, `send_files(...)`, command encoding and status parsing. It can be tested headless against an in-process SCP.
- `src/send_popup.rs`: the popup. It has a receiver list, a scope selector, a progress/result view and, in phase 2, an edit form. It follows the `TagEdit`/`HelpOverlay` style.

### Receiver configuration

The file is TOML: `$DCMTAGGER_CONFIG`, else `$XDG_CONFIG_HOME/dcmtagger/config.toml`, else `~/.config/dcmtagger/config.toml`. The same path is used on every platform, including macOS. That is the usual choice for TUIs and easy to document.

```toml
calling_ae_title = "DCMTAGGER"         # default for all receivers

[[receiver]]
name = "Orthanc local"                 # unique, shown in the picker
ae_title = "ORTHANC"                   # called AE
host = "127.0.0.1"
port = 4242
# calling_ae_title = "OTHER"           # optional per-receiver override
# timeout_secs = 30                    # connect/read/write, default 30
# max_pdu = 16384                      # optional
tls = "off"                            # "off" | "tls" | "mtls"

[[receiver]]
name = "PACS TLS"
ae_title = "PACS"
host = "pacs.example.org"
port = 2762
tls = "mtls"
ca = "~/certs/ca.pem"                  # required for tls/mtls (PEM, one or more certs)
cert = "~/certs/client.pem"            # mtls: client chain (PEM)
key = "~/certs/client.key.pem"         # mtls: PKCS#8/PKCS#1/SEC1 PEM, unencrypted
# server_name = "pacs.example.org"     # TLS SNI/verification name, default = host (IP literals ok if cert has an IP SAN)
```

- **Validation** runs at load and when saving from the form:
  - AE titles are 1–16 characters, with no `\` or control characters and not blank.
  - Port is 1–65535. Host is not empty. Names are unique.
  - For `tls`/`mtls`, the configured paths must exist. A leading `~` is expanded.
- **Invalid config.** It does not stop the app from starting. The popup shows the error, such as "config.toml line 7: unknown tls mode 'ssl'". Receivers that pass validation are still listed.
- **Missing file.** The popup shows "No receivers configured, press a to add (or edit <path>)".
- **No secrets in the file.** It holds only paths to certificates and keys. It is written atomically (temp file + rename) with the default permissions.
- **Who edits the file.**
  - Phase 1: the file is edited by hand and read by the app.
  - Phase 2: a TUI form adds, edits and deletes receivers and rewrites the file with `toml::to_string_pretty`. Comments and formatting are lost. The form says so the first time it saves over a file that has comments. `toml_edit` is the alternative; see Open questions.

### Send UX

- **`s` in browse mode opens the send popup** (`Mode::Send(Box<SendPopup>)`). It is added to the image-hiding check next to `Help`/`Edit`. The popup has:
  - A receiver list (`j/k`). The last used receiver is preselected; it is remembered for the session, not persisted.
  - A scope line (`Tab` cycles). Each scope shows its file count and is computed when the popup opens. Scopes with 0 files are skipped:
    1. **Selected file**: the file of the selected node (`App::selected_file`).
    2. **Selected node**: all files below the selected directory, patient, study, series or tag-header node. They are collected by walking the subtree and gathering `TreeNode.file` markers, without descending below a file node, and `TagSource.filename` (tag orders). This is shown only if the result differs from scope 1.
    3. **Modified files**: `modified_files`.
    4. **All files**: `DicomData` keys, no tree walk.
    - Default: scope 2 if the selection is a hierarchy or directory node, else scope 1.
  - A note line, for example "3 of 120 files have unsaved edits, the edited version is sent". See unsaved edits below.
  - Keys: `Enter` send, `t` test (C-ECHO), `a/e/d` add/edit/delete (phase 2), `Esc` close.
- **Unsaved edits.** The edited version in memory is sent. `full_dataset` already merges the header in memory with the pixel data from disk. Saving is not required. Sending does not change `modified_files`.
- **Changed on disk.** Before reading, the worker compares `file_stamps` with disk, as `save_file` does. If they differ, that file fails with "changed on disk since loading". This prevents merging an old header with new pixel data.
  - This needs a `DicomData::full_dataset_checked(key)`, or `pub(crate)` access to the stamps.
- **Background job.** On `Enter`:
  - The app takes a snapshot: `dicom_data.clone()`, the list of file keys and a `Receiver` clone.
  - It creates `cancel: Arc<AtomicBool>` and an `mpsc` channel, then spawns `std::thread`. The job is in `App.send_job: Option<SendJob>`. Only one job runs at a time.
  - Edits made after the start are not included because the job uses the snapshot.
  - Events: `SendEvent::Progress { done, total, current: String }`, `FileResult { key, outcome: Ok | Warning(String) | Failed(String) }` and `Finished { cancelled: bool, error: Option<String> }`. The error covers association-level failures.
  - `App::run` calls `receive_send_events()` next to `receive_prebuilt_trees()`.
- **Progress display.**
  - While a job runs, `app_title` shows a chip `⇡ 12/200 → ORTHANC`, in the same style as "● N modified". It is not shown in the status line, which is cleared on key presses.
  - If the popup is open, it shows a progress view: gauge, current file, counts of ok, warnings and failures, and a scrollable list of failures.
  - `s` during a running job reopens that view. `x` cancels: it sets the flag, the worker stops before the next file, then sends A-RELEASE. `Esc` closes the view and the job keeps running.
- **Result.**
  - `Finished` sets one status message:
    - all ok: info "Sent 200 file(s) to ORTHANC"
    - warnings only: warn "Sent 200 file(s) to ORTHANC, 3 with warnings"
    - failures: error "Sent 198 of 200 to ORTHANC, failed: a/IM1 (0xA700 out of resources); …", truncated like the save message
  - The full per-file list stays in `SendJob.results` until the next send. `s` opens it.
- **Quit.** `Q` while a job runs warns "Sending in progress, press Q again to cancel and quit". It reuses the `quit_confirmation_pending` pattern. The process exit ends the thread. A best-effort abort is not needed.
- **C-ECHO (`t`).** Also runs in a thread, so a dead host blocks only until the connect timeout. The result goes to a popup line and the status line, for example "ORTHANC: echo ok (12 ms)" or "ORTHANC: connection refused".

### DIMSE and transfer syntax handling (`dimse.rs`)

- **Pre-pass.** The worker reads each file's SOP Class UID (0008,0016), SOP Instance UID (0008,0018) and stored transfer syntax (`meta().transfer_syntax()`) from the header snapshot. UIDs are trimmed of `\0` and spaces.
  - The dataset values are used, not the meta values, because the SOP Instance UID may have been edited.
  - A missing value fails that file with "no SOP Class/Instance UID".
- **Presentation contexts.** One context per distinct `(sop_class, stored_ts)` pair. Transfer syntaxes proposed, in order of preference:
  - Native uncompressed (Implicit LE, Explicit LE, Explicit BE, Deflated): `[stored, Explicit VR LE 1.2.840.10008.1.2.1, Implicit VR LE 1.2.840.10008.1.2]`, deduplicated.
  - Encapsulated (compressed): `[stored]` only. Transcoding needs pixel decoding and depends on the compressed decode task.
  - At most 128 contexts per association (odd IDs 1–255). With more pairs, files are split into several associations, one after the other. The files in a scope are sorted by key, so the order is deterministic.
- **Sending each file:**
  1. Check cancel.
  2. Read with `full_dataset_checked`.
  3. Find the accepted context for its pair. If there is none, fail with "receiver rejected <SOP class name or UID> / <TS name>".
  4. Build the C-STORE-RQ: AffectedSOPClassUID (0000,0002), CommandField (0000,0100) = 0x0001, MessageID (0000,0110) counting from 1, Priority (0000,0700) = 0, CommandDataSetType (0000,0800) = 0x0000, AffectedSOPInstanceUID (0000,1000). Use `command_from_element_iter` and encode with Implicit VR LE.
  5. Send it as one `Pdu::PData` value of type Command with `is_last = true`.
  6. Stream the dataset: `dataset.write_dataset_with_ts(assoc.send_pdata(pc_id), accepted_ts)`, then `finish()`. Only the dataset is written, without file meta. The writer splits into PDUs of the acceptor's max PDU size.
  7. Read the response with `receive()`, gathering command fragments until `is_last`. Parse it with Implicit VR LE. Check Status (0000,0900):
     - `0x0000`: ok
     - `0x0001`, `0xB000`, `0xB006`, `0xB007`: warning, with the hex code and ErrorComment (0000,0902) if present
     - anything else: failure, named for known codes (`0xA7xx` out of resources, `0xA9xx` data set does not match SOP class, `0xCxxx` cannot understand) plus ErrorComment
     - A-ABORT or a closed connection: the current file fails and the remaining files fail with "association aborted"
- **After the last file or a cancel**, call `release()`. A release error after successful stores is only a warning.
- **Errors from `establish`** (refused, timeout, association rejected for a wrong called AE, TLS handshake) end the job: `Finished { error }`. Messages are made readable with `{:#}`. For example, the TLS case: "TLS: invalid peer certificate: UnknownIssuer".
- **Timeouts.** `connection_timeout`, `read_timeout` and `write_timeout` come from `timeout_secs` (default 30 s). A receiver that hangs therefore cannot block the worker forever, and cancel takes effect after at most one timeout.
- **C-ECHO.** Presentation context Verification 1.2.840.10008.1.1 with Implicit VR LE. CommandField = 0x0030, CommandDataSetType = 0x0101. The response status must be 0x0000. Then `release()`.
- **Hook for later transforms.** `send_files` takes `prepare: impl Fn(&mut Dataset) -> Result<()>`, which is `Ok` by default and runs on each full dataset before encoding. A later "send anonymized" option can plug in there without touching the network code.

### TLS / mTLS (`receivers.rs::tls_client_config`)

- **Trust.** `RootCertStore` from `ca`, loaded with `CertificateDer::pem_file_iter` (rustls-pki-types `PemObject`, no extra crate). Normal webpki verification is used. A name mismatch or expired certificate is an error. There is **no** "skip verification" option.
- **mTLS.** `with_client_auth_cert(certs from cert, PrivateKeyDer::from_pem_file(key))`. Plain TLS uses `with_no_client_auth()`.
- **Server name.** `server_name` or `host`, through `.server_name()`. IP literals work only if the server certificate has an IP SAN.
- **When it is built.** The config is built at the start of each job or echo, so changed certificate files take effect without a restart. Errors such as "key file contains no private key" are shown as job errors.

## Implementation steps

### Phase 1: plain C-STORE and C-ECHO, config read-only

1. In `Cargo.toml`, add `dicom-ul = "0.10"` (no features yet), `serde`, `toml`. Run `cargo tree -d` and check that the duplicate dicom 0.10 crates compile.
2. `receivers.rs`: `ReceiverConfig { calling_ae_title, receivers: Vec<Receiver> }` with serde (`#[serde(rename = "receiver")]`). Add `config_path()`, `load(path) -> Result<ReceiverConfig>` with validation, and `TlsMode` (in phase 1 only `Off` is accepted; others give "TLS not supported yet").
3. `dimse.rs`: command building/parsing helpers, `echo`, `send_files(receiver, data: DicomData, keys, cancel, events: Sender<SendEvent>, prepare)`. Generic over the stream type: `ClientAssociation<S: Read + Write + CloseSocket>`. Check the trait bounds in 0.10 and use whatever `establish` returns, so phase 3 only adds a branch.
4. `dicom.rs`: `full_dataset_checked(key)`, the stamp check plus `full_dataset`.
5. `app.rs`:
   - `Mode::Send`, the `s` key, `SendJob`, `receive_send_events` in `run`, title chip, quit guard, image hiding.
   - Scope collection: `files_below(node_id)` in `tree_widget.rs`, which returns file keys using `file` markers and `source`.
6. `send_popup.rs`: list, scope, note, progress/result view, render plus key handling.
7. `help.rs` and `README.md`: add the `s` line in the same section in both (drift tests). README also gets a "Sending to DICOM receivers" section with an example config.
8. Update AGENTS.md (Dependencies, Architecture module list, a Data Flow item "Send") and TODO.md.

### Phase 2: receiver management in the TUI

1. Popup keys `a` add, `e` edit, `d` delete (press `d` twice to confirm).
2. The form uses one `tui-textarea` line per field: name, AE title, host, port, calling AE, timeout, TLS mode (cycled with `←/→`), CA, cert, key, server name. TLS path fields are shown only when TLS is on. `Tab`/`Shift+Tab` move between fields, `Enter` validates and saves, `Esc` cancels.
3. `receivers::save(path, &config)` writes atomically with temp + rename and creates the directory. Failures go to the status line, and the in-memory list stays changed for the session.
4. `--config <path>` CLI option (optional; `DCMTAGGER_CONFIG` already covers it).

### Phase 3: TLS and mTLS

1. Enable `dicom-ul` `sync-tls` and add `rustls` with `ring`.
2. Add `tls_client_config(&Receiver)`. In `send_files`/`echo`, branch on `TlsMode` to `establish` or `establish_tls`. The DIMSE code stays the same because it is generic over the stream.
3. Form fields for TLS (phase 2 form) and validation that the files exist.
4. A popup badge per receiver: `TLS` or `mTLS`.

## Tests

All tests are headless and inline in `#[cfg(test)]` modules, as the conventions require.

- **Test SCP helper** (`dimse::tests`, shared through a `#[cfg(test)] pub(crate) mod test_scp`):
  - Bind `TcpListener` to `127.0.0.1:0`. `dicom-ul`'s own tests do this on `localhost:0`, so an in-process SCP works.
  - Spawn a thread running `ServerAssociationOptions::new().accept_any().ae_title("TEST-SCP").with_abstract_syntax(..)/promiscuous(true)` plus configurable transfer syntaxes.
  - Serve C-ECHO and C-STORE in a loop until release. Store `(sop_instance_uid, ts, Vec<u8>)` in an `Arc<Mutex<Vec<_>>>`.
  - The status to reply can be set per instance, for example force `0xA700` for one UID or `0xB000` for another.
  - Return the port and a join handle.
- **Phase 1 tests:**
  - Echo ok. Echo to a closed port gives an error within the timeout (use a port from a listener bound and then dropped).
  - Send `testdata/test.dcm` + `test2.dcm`. The received bytes parse with the accepted TS. Header elements match the in-memory header. PixelData length matches the file on disk.
  - An edited header (put an element through `dicom_obj_for_source_mut`) is sent edited without saving.
  - The SCP accepts only Implicit VR LE, so Explicit LE input is re-encoded and the dataset parses identically.
  - The SCP rejects the SOP class, so the file fails with the "rejected" message and the others still send.
  - Status handling: warning vs failure codes map to the right outcome. A failure in one file does not stop the others.
  - Cancel: the flag is set after the first `FileResult`, so the remaining files are not sent, `Finished { cancelled: true }`, and the association is released.
  - Changed on disk: copy the file to a temp dir, load it, touch or append to it, then send. That file fails.
  - More than 128 `(sop, ts)` pairs split into several associations. This is a unit test on the grouping function, with no network.
  - Config: parse the example, validation errors (AE too long, bad port, duplicate name, unknown TLS mode), missing file means empty, `~` expansion.
  - App: `s` opens the popup. Scope counts for the file, series, all and modified scopes in orders 1, 2 and 4. The title chip renders while a job runs (fake channel events). `Q` guard while sending. The footer and title are checked by rendering into a `Buffer` as existing tests do.
- **Phase 2 tests:** the form validation. Save + reload round-trip into a temp dir via `DCMTAGGER_CONFIG`; prefer passing the path explicitly in tests, not the environment variable.
- **Phase 3 tests:**
  - Certificates are made **at test time with `rcgen`** (dev-dependency): CA, server certificate (SAN `127.0.0.1` + `localhost`) and client certificate, written to a unique temp dir under a `OnceLock`, as in dicom-ul's `association_tls.rs`. Nothing key-shaped goes in the repo, so secret scanners have nothing to flag and no expiry dates need maintaining.
  - The SCP side uses `rustls::ServerConfig` with `WebPkiClientVerifier` for mTLS.
  - Cases: TLS echo + store ok. Wrong CA gives a handshake error. mTLS without a client certificate is rejected. `server_name` mismatch is an error.
  - If `rcgen` cannot be added (no network), fall back to test-only self-signed PEMs under `testdata/tls/` with a 100-year validity and a README that says "test only". That is acceptable, but second choice.
- Temp dirs follow the existing pattern (`std::env::temp_dir()` + pid + name).

## Edge cases

- Headers only in memory: the send path must never encode `dataset(key)` directly, only `full_dataset_checked`. A test should catch the PixelData length.
- A single-file input works because `file_path` returns `root_path`.
- Edited SOP Instance UID: the command uses the dataset value and the meta value is ignored. Saving still writes stale meta; that is not part of this task and could be noted in TODO.
- Explicit VR Big Endian or Deflated input: re-encoded to Explicit LE or Implicit LE if the receiver does not accept the stored TS. The in-memory dataset is already decoded. Writing Deflated as-is depends on registry support in 0.8; if encoding fails, the fallback order already prefers re-encoding, so propose Deflated last or not at all. Verify during implementation.
- Compressed input that the receiver will not accept: a clear failure for that file until transcoding exists.
- Private or UN elements under Implicit VR re-encoding lose the VR as the standard allows. Explicit LE is preferred to avoid that.
- Duplicate SOP Instance UIDs in a scope: sent as they are. Receiver warnings or overwrites are reported per file.
- A very large scope (11k files / 7 GB): sequential, one file in memory at a time. A tree walk only for scope 2, which stops at file nodes. "All" uses the keys.
- Edits, undo or save during a job: the job sends the snapshot from its start. Saving during a send is allowed because the worker reads the old file or the newly renamed one. The stamp check compares against the snapshot's stamps, so a file saved during the job fails with "changed on disk", which is acceptable. Alternative: block `w` while sending (see Open questions).
- IPv6 host literals: pass `(host.as_str(), port)` to `ToSocketAddrs`. Do not format `host:port`.
- Calling or called AE titles with spaces or lowercase are allowed and sent as written.
- Receiver max PDU is handled by `PDataWriter`. Our max PDU defaults to dicom-ul's default.
- A terminal resize or popup close during a job has no effect on the job.
- Without network access on the machine, the echo error shows on the status line, and the app keeps running.

## Touched files and conflict risk

| File | Change | Conflict risk |
| --- | --- | --- |
| `Cargo.toml`, `Cargo.lock` | dicom-ul, serde, toml, rustls, rcgen (dev) | Medium: compressed decode (`dicom-pixeldata`, likely 0.10 → stack upgrade) touches the same lines; merge the lock last |
| `src/app.rs` | `Mode::Send`, `s` key, `SendJob`, run loop poll, title chip, quit guard, image hiding | **High**: every UI task touches `Mode`, `handle_key_event`, `render`; keep the additions small and in their own methods |
| `src/tree_widget.rs` | `files_below(node_id)` | Low; **Performance B** (lazy subtrees) would break a tree walk; then compute scope 2 from `DicomData` grouping (series/study UID) |
| `src/dicom.rs` | `full_dataset_checked` | Low (one method near `full_dataset`) |
| `src/help.rs`, `README.md` | `s` key line, README section | Medium: other tasks add keys in the same section (simple text merges) |
| `src/receivers.rs`, `src/dimse.rs`, `src/send_popup.rs`, `src/main.rs` (`mod` lines) | new | None / trivial |
| `AGENTS.md`, `TODO.md` | docs | Low |

How this task relates to other open tasks:

- **Anonymization:** if it is done as undoable edits in memory, sending sends the anonymized state automatically. If it becomes an export-time transform, it plugs into the `prepare` hook. There is no ordering dependency.
- **Multi-file edit, editing all tag types, move series:** no interaction beyond the files being in `modified_files`. Sending works on whatever is in memory.
- **Compressed decode:** unlocks a transcoding fallback when a receiver rejects a compressed TS (later follow-up). It probably moves the stack to 0.10, which removes the duplicate dicom crates.
- **visible_nodes performance, cine zlib:** no interaction.

## Open questions

1. **dicom-rs version.** Use `dicom-ul` 0.10 next to the 0.8 stack (two copies of encoding/core), or upgrade everything to 0.10 first? *Recommendation:* mix now, since the boundary is only bytes and UID strings. Upgrade the stack as its own task together with compressed decode.
2. **Unsaved edits.** Send the edited version in memory, or require saving first? *Recommendation:* send the edited version, with the note line in the popup.
3. **Config location.** *Recommendation:* `~/.config/dcmtagger/config.toml` on every platform (`XDG_CONFIG_HOME` honored, `DCMTAGGER_CONFIG` override), instead of `~/Library/Application Support` on macOS.
4. **Receiver management.** TUI form, or config file only? *Recommendation:* TUI form (phase 2), rewriting the file with `toml` (comments lost, documented). If keeping comments matters, use `toml_edit` instead, which is cached locally and adds a bit more code.
5. **TLS trust.** Require a `ca` file, or also allow system roots? *Recommendation:* require `ca` (DICOM TLS almost always uses a private CA). Add system roots (`rustls-native-certs` or `rustls-platform-verifier`) only if asked.
6. **Key and scopes.** *Recommendation:* `s` opens the popup. Offer the selected file, selected node, modified files and all files.
7. **Saving during a send.** Allow it (files saved during the job may fail with "changed on disk"), or block `w` while sending? *Recommendation:* block `w` with the info message "Wait for the send to finish (s shows progress)". It is simpler to reason about.
8. **Parallelism.** Use several associations at once for speed? *Recommendation:* no, send one after the other. Add a `parallel = n` receiver option later if needed.
9. **Test certificates.** *Recommendation:* generate them at test time with `rcgen`. Fall back to checked-in, clearly test-only PEMs only if the dependency cannot be fetched.

## Kurzfassung (Deutsch)

- Neue Module: `receivers.rs` (Konfiguration, TLS), `dimse.rs` (C-STORE/C-ECHO, headless testbar) und `send_popup.rs` (UI); in `app.rs` kommen nur Mode, Taste und Job-Polling dazu.
- Netzwerk über `dicom-ul` 0.10 (synchrone API, Feature `sync-tls`) neben dem dicom-0.8-Stack. Die Grenze ist nur Bytes und UID-Strings; ein Stack-Upgrade wäre eine eigene Aufgabe.
- Empfänger stehen in `~/.config/dcmtagger/config.toml` (TOML mit serde): Name, AE-Titel, Host, Port, optionaler Calling-AE, Timeout, `tls = off|tls|mtls` mit Pfaden zu CA, Zertifikat und Schlüssel.
- `s` öffnet das Sende-Popup: Empfänger und Umfang wählen (Datei, Knoten/Serie, geänderte Dateien, alle), `t` macht einen Echo-Test, `Enter` sendet.
- Gesendet wird der Stand im Speicher (Header aus dem Speicher, Pixeldaten von der Platte über `full_dataset`), ohne vorher zu speichern. Wurde eine Datei seit dem Laden auf der Platte geändert, schlägt sie fehl.
- Gesendet wird im Hintergrund-Thread mit Snapshot und Channel, wie beim Prebuild. Der Fortschritt steht als Chip im Titel, das Ergebnis pro Datei im Popup, `x` bricht ab. `Q` warnt, solange gesendet wird.
- Transfer-Syntax: die gespeicherte wird zuerst angeboten. Unkomprimierte Daten können auf Explicit oder Implicit VR LE ausweichen; für komprimierte gibt es vorerst keine Umkodierung (folgt mit der Compressed-Decode-Aufgabe).
- Phasen: (1) einfacher C-STORE/C-ECHO, Konfiguration nur lesen; (2) Empfänger in der TUI verwalten; (3) TLS/mTLS mit rustls und `ring`.
- Tests laufen gegen einen SCP im Prozess auf 127.0.0.1 mit zufälligem Port. TLS-Testzertifikate werden zur Testzeit mit `rcgen` erzeugt, damit keine Schlüssel im Repo liegen.
- Hohes Konfliktrisiko nur in `app.rs` und `Cargo.lock`. Anonymisierung kann später über den `prepare`-Hook angedockt werden.

## Approved amendment (2026-12-20)

- `s` opens the popup with the list of configured receivers. The **last used receiver is always preselected**, and it is
  persisted across sessions in a small state file next to the config (`~/.config/dcmtagger/state.toml`, key
  `last_receiver`), so the config file with its comments is never rewritten for this. If there is no state yet, the first
  receiver is preselected.
- The default scope is preselected as described in "Send UX", so a single `Enter` starts sending right away.
- All recommendations in "Open questions" are approved.

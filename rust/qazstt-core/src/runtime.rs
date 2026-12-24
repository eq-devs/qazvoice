//! ONNX Runtime set-up shared by every model: one environment per process, CPU
//! sessions whose weights are mapped from the model file, and run options that
//! hand the arena's memory back after a run.

use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;

use ort::environment::Environment;
use ort::session::builder::{GraphOptimizationLevel, SessionBuilder};
use ort::session::{RunOptions, Session};

use crate::backend::BackendError;

/// The process-wide ONNX Runtime environment (only one may exist per process;
/// every session of the crate is built against it).
///
/// `onnx-dynamic`: dlopens libonnxruntime first. Uses `ORT_DYLIB_PATH` if set,
/// else the platform library name (on Android the APK's `libonnxruntime.so`
/// from onnxruntime-android is found by soname).
fn environment() -> Result<&'static Environment, BackendError> {
    static ENV: std::sync::OnceLock<Result<Environment, String>> = std::sync::OnceLock::new();
    ENV.get_or_init(|| {
        #[cfg(feature = "onnx-dynamic")]
        let builder = {
            let lib = std::env::var("ORT_DYLIB_PATH").unwrap_or_else(|_| {
                if cfg!(target_os = "macos") { "libonnxruntime.dylib".into() }
                else if cfg!(target_os = "windows") { "onnxruntime.dll".into() }
                else { "libonnxruntime.so".into() }
            });
            ort::init_from(&lib).map_err(|e| format!("loading {lib}: {e}"))?
        };
        #[cfg(not(feature = "onnx-dynamic"))]
        let builder = ort::init();
        builder.with_name("qazstt").build().map_err(|e| format!("ONNX Runtime environment: {e}"))
    })
    .as_ref()
    .map_err(|e| BackendError::ModelLoad(e.clone()))
}

/// Loads ONNX Runtime if it is not loaded yet (needed before any `ort` value
/// is made outside a session, such as run options).
pub(crate) fn ensure_runtime() -> Result<(), BackendError> {
    environment().map(|_| ())
}

/// Where a session's weights live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Weights {
    /// Mapped from the model file ([`graph_in_place`]): no second copy in
    /// memory, and what is resident belongs to the page cache, which the
    /// system can drop and read back, not to the app's own memory.
    Mapped,
    /// Copied into ONNX Runtime's buffers, as ONNX Runtime does on its own.
    Copied,
}

/// Whether sessions map their weights. Off on 32-bit targets: a mapped tensor
/// starts wherever its bytes sit in the file, and 32-bit ARM faults on a
/// float read from an address that is not a multiple of 4 (64-bit ARM and x86
/// read from any address). `QAZVOICE_MAP_WEIGHTS=0` turns it off, to compare.
pub(crate) fn map_weights() -> bool {
    cfg!(target_pointer_width = "64") && !std::env::var("QAZVOICE_MAP_WEIGHTS").is_ok_and(|v| v == "0")
}

/// What a session is tuned for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tuning {
    /// ONNX Runtime keeps its own re-ordered ("pre-packed") copy of the
    /// weights of matrix products: the fastest runs. For models that run
    /// many times a second (voice, token decoder, voice activity).
    Speed,
    /// No pre-packed copy: the weights are re-ordered during each run
    /// instead, which costs a few milliseconds per run and saves memory about
    /// equal to those weights. For models that run once per utterance.
    Memory,
}

/// CPU session options shared by every model in the crate. To compare:
/// `QAZVOICE_PREPACK=1` / `=0` sets every session to [`Tuning::Speed`] /
/// [`Tuning::Memory`], and `QAZVOICE_SPIN=0` makes idle threads sleep at once
/// instead of spinning for the next piece of work (ONNX Runtime's default).
fn builder(threads: usize, tuning: Tuning) -> ort::Result<SessionBuilder> {
    let env = environment().map_err(|e| ort::Error::new(e.to_string()))?;
    // GraphOptimizationLevel::All = rc.10's Level3 (rc.15's Level3 is ORT_ENABLE_LAYOUT,
    // which onnxruntime < 1.23 rejects).
    let spin = !std::env::var("QAZVOICE_SPIN").is_ok_and(|v| v == "0");
    let builder = Session::builder(env)?
        .with_optimization_level(GraphOptimizationLevel::All)?
        .with_intra_threads(threads.max(1))?
        .with_intra_op_spinning(spin)?;
    let prepack = match std::env::var("QAZVOICE_PREPACK").as_deref() {
        Ok("0") => false,
        Ok("1") => true,
        _ => tuning == Tuning::Speed,
    };
    Ok(if prepack { builder } else { builder.with_prepacking(false)? })
}

/// A CPU session for the model file `path`, with its weights mapped from that
/// file where that can be done ([`graph_in_place`]) and copied otherwise.
pub(crate) fn cpu_session(path: &Path, threads: usize, tuning: Tuning) -> Result<(Session, Weights), BackendError> {
    open(path, threads, tuning, map_weights())
}

/// As [`cpu_session`], with the choice whether to map the weights.
pub(crate) fn open(path: &Path, threads: usize, tuning: Tuning, map: bool) -> Result<(Session, Weights), BackendError> {
    if map {
        if let Some(session) = mapped_session(path, threads, tuning) {
            return Ok((session, Weights::Mapped));
        }
    }
    let session = builder(threads, tuning).and_then(|mut b| b.commit_from_file(path));
    Ok((session.map_err(|e| BackendError::ModelLoad(format!("{}: {e}", path.display())))?, Weights::Copied))
}

/// `None` when mapping does not apply (the file is not ONNX in this layout,
/// its weights are external already, or less than half of it is weights that
/// can stay in place) or ONNX Runtime refuses the result; the caller then
/// loads the file as it is, which also reports what is wrong with it.
fn mapped_session(path: &Path, threads: usize, tuning: Tuning) -> Option<Session> {
    let name = path.file_name()?.to_str()?;
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new(".")).to_str()?;
    let file = identity(path)?;
    let (graph, in_place) = graph_in_place(path, name).ok()?;
    if in_place < graph.len() as u64 {
        return None;
    }
    // The graph is given from memory, so ONNX Runtime is told where the
    // external data it names (the model file) is.
    let mut builder = builder(threads, tuning).ok()?.with_config_entry("session.model_external_initializers_file_folder_path", dir).ok()?;
    let session = builder.commit_from_memory(&graph).ok()?;
    // ONNX Runtime opened the file by name after the graph was read from it.
    // Had another file taken that name in between (a model update), the
    // offsets would belong to the wrong file.
    (identity(path)? == file).then_some(session)
}

/// Tells a file from one that replaces it under the same name. The weights
/// stay mapped from the file that was opened, whatever happens to the name
/// later: a model may be deleted or updated (by renaming, as the plugin's
/// installers do) while it is loaded. A model file must never be rewritten in
/// place while it is loaded.
fn identity(path: &Path) -> Option<(u64, std::time::SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let inode = 0;
    Some((meta.len(), meta.modified().ok()?, inode))
}

/// Run options for the large models (encoder, punctuation, voice): ONNX
/// Runtime hands the CPU arena's unused memory back after each run, so one
/// long input does not keep its buffers for the life of the process, while
/// each run still allocates from the arena. Measured on the TTS voice: same
/// speed, about 270 MB less resident memory per voice after synthesis.
pub(crate) fn run_options() -> &'static RunOptions {
    struct Opts(RunOptions);
    // SAFETY: ONNX Runtime's run options are read-only during a run; they are
    // only shared here, never changed after `new_run_options` returns.
    unsafe impl Send for Opts {}
    unsafe impl Sync for Opts {}
    static OPTS: std::sync::OnceLock<Opts> = std::sync::OnceLock::new();
    &OPTS.get_or_init(|| Opts(new_run_options().expect("run options"))).0
}

/// Run options with the setting of [`run_options`] for one owner, which can
/// then terminate its own runs without touching other sessions.
pub(crate) fn new_run_options() -> ort::Result<RunOptions> {
    let mut o = RunOptions::new()?;
    o.set("memory.enable_memory_arena_shrinkage", "cpu:0")?;
    Ok(o)
}

/// Weight tensors smaller than this stay in the graph: every mapped tensor
/// is its own mapping, at least one page long.
const MIN_MAPPED_BYTES: u64 = 4096;

/// The model `path` without its large weights: each tensor of at least
/// [`MIN_MAPPED_BYTES`] is declared as ONNX *external data* found in the file
/// `file_name` (the model file itself) at the offset where its bytes are.
/// ONNX Runtime maps external data instead of copying it, so the weights are
/// read from disk when first used and never exist twice in memory. Nothing is
/// written to disk and the file is read only up to its graph (about 1 MB of a
/// 170 MB model).
///
/// Covers initializers and the tensors of `Constant` nodes of the main graph
/// that store their data as raw bytes. Returns the graph and how many bytes
/// of weights it leaves in the file. Fails on a file that is not ONNX or
/// already uses external data.
pub(crate) fn graph_in_place(path: &Path, file_name: &str) -> io::Result<(Vec<u8>, u64)> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut src = Source { file: BufReader::new(file), pos: 0, in_place: 0 };
    let mut out = Vec::new();
    rewrite(&mut src, len, Message::Model, file_name, &mut out)?;
    Ok((out, src.in_place))
}

/// The protobuf messages of an ONNX file that lead to weight tensors.
#[derive(Clone, Copy, PartialEq)]
enum Message {
    Model,
    Graph,
    Node,
    Attribute,
    Tensor,
}

impl Message {
    /// The message in length-delimited field `field` of this one, if it is one of ours.
    fn child(self, field: u64) -> Option<Message> {
        match (self, field) {
            (Message::Model, 7) => Some(Message::Graph),      // ModelProto.graph
            (Message::Graph, 1) => Some(Message::Node),       // GraphProto.node
            (Message::Graph, 5) => Some(Message::Tensor),     // GraphProto.initializer
            (Message::Node, 5) => Some(Message::Attribute),   // NodeProto.attribute
            (Message::Attribute, 5) => Some(Message::Tensor), // AttributeProto.t
            _ => None,
        }
    }
}

const RAW_DATA: u64 = 9; // TensorProto.raw_data
const EXTERNAL_DATA: u64 = 13; // TensorProto.external_data: repeated { key = 1, value = 2 }
const DATA_LOCATION: u64 = 14; // TensorProto.data_location: 0 = in the message, 1 = external

struct Source {
    file: BufReader<File>,
    pos: u64,
    /// Bytes of weights left in the file so far.
    in_place: u64,
}

impl Source {
    fn varint(&mut self) -> io::Result<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let mut b = [0u8];
            self.file.read_exact(&mut b)?;
            self.pos += 1;
            v |= u64::from(b[0] & 0x7f) << shift;
            if b[0] & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(invalid("varint too long"))
    }

    fn skip(&mut self, n: u64) -> io::Result<()> {
        self.file.seek_relative(n as i64)?;
        self.pos += n;
        Ok(())
    }

    fn copy(&mut self, n: u64, out: &mut Vec<u8>) -> io::Result<()> {
        let at = out.len();
        out.resize(at + n as usize, 0);
        self.file.read_exact(&mut out[at..])?;
        self.pos += n;
        Ok(())
    }
}

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Length-delimited field `field` with `bytes` as its content.
fn put_bytes(out: &mut Vec<u8>, field: u64, bytes: &[u8]) {
    put_varint(out, field << 3 | 2);
    put_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// Copies message `kind`, which ends at offset `end` of `src`, to `out`,
/// leaving the raw data of large tensors behind.
fn rewrite(src: &mut Source, end: u64, kind: Message, file_name: &str, out: &mut Vec<u8>) -> io::Result<()> {
    // Raw data of this tensor that stays in the file: (offset, length).
    let mut left: Option<(u64, u64)> = None;
    while src.pos < end {
        let key = src.varint()?;
        let (field, wire) = (key >> 3, key & 7);
        // Every length is checked against the enclosing message before
        // anything is allocated for it: a damaged file cannot ask for more
        // memory than its own size.
        let room = end.saturating_sub(src.pos);
        match wire {
            0 => {
                let v = src.varint()?;
                if kind == Message::Tensor && field == DATA_LOCATION {
                    if v != 0 {
                        return Err(invalid("weights are already external"));
                    }
                    continue; // "in the message" is the default; set again below if that changes
                }
                put_varint(out, key);
                put_varint(out, v);
            }
            1 | 5 => {
                let n = if wire == 1 { 8 } else { 4 };
                if n > room {
                    return Err(invalid("field past the end of its message"));
                }
                put_varint(out, key);
                src.copy(n, out)?;
            }
            2 => {
                let n = src.varint()?;
                if n > end.saturating_sub(src.pos) {
                    return Err(invalid("field past the end of its message"));
                }
                if let Some(child) = kind.child(field) {
                    let mut inner = Vec::new();
                    rewrite(src, src.pos + n, child, file_name, &mut inner)?;
                    put_bytes(out, field, &inner);
                } else if kind == Message::Tensor && field == RAW_DATA && n >= MIN_MAPPED_BYTES && left.is_none() {
                    left = Some((src.pos, n));
                    src.skip(n)?;
                } else if kind == Message::Tensor && field == EXTERNAL_DATA {
                    return Err(invalid("weights are already external"));
                } else {
                    put_varint(out, key);
                    put_varint(out, n);
                    src.copy(n, out)?;
                }
            }
            _ => return Err(invalid("not an ONNX file")),
        }
    }
    if src.pos != end {
        return Err(invalid("field past the end of its message"));
    }
    if let Some((offset, length)) = left {
        src.in_place += length;
        for (key, value) in [("location", file_name.to_string()), ("offset", offset.to_string()), ("length", length.to_string())] {
            let mut entry = Vec::new();
            put_bytes(&mut entry, 1, key.as_bytes());
            put_bytes(&mut entry, 2, value.as_bytes());
            put_bytes(out, EXTERNAL_DATA, &entry);
        }
        put_varint(out, DATA_LOCATION << 3);
        put_varint(out, 1);
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ort::value::Tensor;

    fn varint_field(out: &mut Vec<u8>, field: u64, v: u64) {
        put_varint(out, field << 3);
        put_varint(out, v);
    }

    fn message(fields: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
        let mut m = Vec::new();
        fields(&mut m);
        m
    }

    /// ValueInfoProto of a float tensor `[n]`.
    fn value_info(name: &str, n: u64) -> Vec<u8> {
        let dim = message(|d| varint_field(d, 1, n));
        let shape = message(|s| put_bytes(s, 1, &dim));
        let tensor = message(|t| {
            varint_field(t, 1, 1);
            put_bytes(t, 2, &shape);
        });
        let ty = message(|t| put_bytes(t, 1, &tensor));
        message(|v| {
            put_bytes(v, 1, name.as_bytes());
            put_bytes(v, 2, &ty);
        })
    }

    /// A float tensor `[n]` named `name` with `values` as raw data.
    fn tensor(name: &str, values: &[f32]) -> Vec<u8> {
        message(|t| {
            varint_field(t, 1, values.len() as u64);
            varint_field(t, 2, 1);
            put_bytes(t, 8, name.as_bytes());
            put_bytes(t, RAW_DATA, &values.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>());
            varint_field(t, DATA_LOCATION, 0);
        })
    }

    /// `y = x + w + c + s` over float `[n]`: `w` a large initializer, `c` a
    /// large `Constant` node, `s` a small initializer (one value, broadcast).
    pub(crate) fn tiny_model(n: usize) -> (Vec<u8>, Vec<f32>) {
        let w: Vec<f32> = (0..n).map(|i| i as f32 * 0.5).collect();
        let c: Vec<f32> = (0..n).map(|i| 1000.0 - i as f32).collect();
        let node = |op: &str, inputs: &[&str], output: &str, attr: Option<Vec<u8>>| {
            message(|m| {
                for i in inputs {
                    put_bytes(m, 1, i.as_bytes());
                }
                put_bytes(m, 2, output.as_bytes());
                put_bytes(m, 4, op.as_bytes());
                if let Some(a) = attr {
                    put_bytes(m, 5, &a);
                }
            })
        };
        let value = message(|a| {
            put_bytes(a, 1, b"value");
            put_bytes(a, 5, &tensor("", &c));
            varint_field(a, 20, 4); // AttributeProto.type = TENSOR
        });
        let graph = message(|g| {
            put_bytes(g, 1, &node("Constant", &[], "c", Some(value)));
            put_bytes(g, 1, &node("Add", &["x", "w"], "xw", None));
            put_bytes(g, 1, &node("Add", &["xw", "c"], "xwc", None));
            put_bytes(g, 1, &node("Add", &["xwc", "s"], "y", None));
            put_bytes(g, 2, b"tiny");
            put_bytes(g, 5, &tensor("w", &w));
            put_bytes(g, 5, &tensor("s", &[0.25]));
            put_bytes(g, 11, &value_info("x", n as u64));
            put_bytes(g, 12, &value_info("y", n as u64));
        });
        let opset = message(|o| varint_field(o, 2, 13));
        let model = message(|m| {
            varint_field(m, 1, 8);
            put_bytes(m, 7, &graph);
            put_bytes(m, 8, &opset);
        });
        (model, w.iter().zip(&c).map(|(w, c)| w + c + 0.25).collect())
    }

    fn temp_model(tag: &str, bytes: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("qazvoice-runtime-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tiny.onnx");
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn large_weights_stay_in_the_file_and_small_ones_in_the_graph() {
        let n = 2048; // 8 KiB per tensor
        let (model, _) = tiny_model(n);
        let path = temp_model("layout", &model);
        let (graph, in_place) = graph_in_place(&path, "tiny.onnx").unwrap();
        assert!(graph.len() < 1024, "{} bytes of graph for a {} byte model", graph.len(), model.len());
        assert_eq!(in_place, 2 * 4 * n as u64);
        // Both large tensors are named with where their bytes are, and those
        // bytes are the values.
        let text = String::from_utf8_lossy(&graph);
        let offsets: Vec<usize> = text.match_indices("offset").map(|(i, _)| {
            let digits: String = text[i + 8..].chars().take_while(char::is_ascii_digit).collect();
            digits.parse().unwrap()
        }).collect();
        assert_eq!(offsets.len(), 2, "{text}");
        for at in offsets {
            let first = f32::from_le_bytes(model[at..at + 4].try_into().unwrap());
            assert!(first == 0.0 || first == 1000.0, "{first}");
        }
        assert_eq!(text.matches("tiny.onnx").count(), 2);
        // The small initializer is still there as it was.
        assert!(graph.windows(4).any(|w| w == 0.25f32.to_le_bytes()));
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_session_with_mapped_weights_computes_what_the_file_says() {
        let n = 2048;
        let (model, expect) = tiny_model(n);
        let path = temp_model("run", &model);
        let x: Vec<f32> = (0..n).map(|i| (i % 7) as f32).collect();
        let run = |session: &mut Session| -> Vec<f32> {
            let input = Tensor::from_array(([n], x.clone())).unwrap();
            let out = session.run(ort::inputs!["x" => input]).unwrap();
            out[0].try_extract_tensor::<f32>().unwrap().1.to_vec()
        };
        let (mut session, weights) = open(&path, 1, Tuning::Speed, true).unwrap();
        assert_eq!(weights, Weights::Mapped);
        let mapped = run(&mut session);
        let (mut plain, weights) = open(&path, 1, Tuning::Memory, false).unwrap();
        assert_eq!(weights, Weights::Copied);
        assert_eq!(mapped, run(&mut plain));
        assert_eq!(mapped, x.iter().zip(&expect).map(|(x, e)| x + e).collect::<Vec<f32>>());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// An update or a removal while the model is loaded: the session keeps
    /// computing with the weights it was opened with.
    #[test]
    fn a_loaded_model_survives_its_file_being_replaced_or_deleted() {
        let n = 2048;
        let (model, expect) = tiny_model(n);
        let path = temp_model("replace", &model);
        let (mut session, weights) = open(&path, 1, Tuning::Speed, true).unwrap();
        assert_eq!(weights, Weights::Mapped);
        let run = |session: &mut Session| -> Vec<f32> {
            let input = Tensor::from_array(([n], vec![0f32; n])).unwrap();
            session.run(ort::inputs!["x" => input]).unwrap()[0].try_extract_tensor::<f32>().unwrap().1.to_vec()
        };
        let before = identity(&path).unwrap();
        // The update arrives as another file, renamed over the old one.
        let update = path.with_extension("new");
        std::fs::write(&update, vec![0xffu8; model.len()]).unwrap();
        std::fs::rename(&update, &path).unwrap();
        assert_ne!(identity(&path).unwrap(), before);
        assert_eq!(run(&mut session), expect);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        assert_eq!(run(&mut session), expect);
    }

    #[test]
    fn a_model_of_small_weights_is_loaded_as_it_is() {
        let (model, expect) = tiny_model(64); // 256 bytes per tensor: nothing to map
        let path = temp_model("small", &model);
        assert_eq!(graph_in_place(&path, "tiny.onnx").unwrap().1, 0);
        let (mut session, weights) = open(&path, 1, Tuning::Speed, true).unwrap();
        assert_eq!(weights, Weights::Copied);
        let input = Tensor::from_array(([64usize], vec![0f32; 64])).unwrap();
        let out = session.run(ort::inputs!["x" => input]).unwrap();
        assert_eq!(out[0].try_extract_tensor::<f32>().unwrap().1, expect);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn damaged_and_foreign_files_are_refused_without_large_allocations() {
        let (model, _) = tiny_model(2048);
        // Cut anywhere: an error, never a panic.
        for cut in [0, 1, 7, 100, model.len() / 2, model.len() - 1] {
            let path = temp_model(&format!("cut{cut}"), &model[..cut]);
            if cut > 0 {
                assert!(graph_in_place(&path, "tiny.onnx").is_err(), "cut at {cut}");
            }
            std::fs::remove_dir_all(path.parent().unwrap()).ok();
        }
        // A length that claims more than the file holds.
        let mut huge = Vec::new();
        put_varint(&mut huge, 7 << 3 | 2);
        put_varint(&mut huge, u64::MAX / 2);
        let path = temp_model("huge", &huge);
        assert!(graph_in_place(&path, "tiny.onnx").is_err());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
        // Weights that are external already: left to ONNX Runtime.
        let external = message(|t| {
            put_bytes(t, 8, b"w");
            varint_field(t, DATA_LOCATION, 1);
        });
        let graph = message(|g| put_bytes(g, 5, &external));
        let model = message(|m| put_bytes(m, 7, &graph));
        let path = temp_model("external", &model);
        assert!(graph_in_place(&path, "tiny.onnx").is_err());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }
}

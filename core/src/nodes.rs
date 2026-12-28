//! Connected nodes, and calls that survive losing the connection or this process.
use crate::store::Store;
use anyhow::{Result, anyhow, bail};
use hyper_util::rt::TokioIo;
use std::{collections::HashMap, pin::Pin, sync::{Arc, Mutex}, task::{Context, Poll}, time::Duration};
use tokio::{io::{AsyncRead, AsyncWrite, ReadBuf}, sync::watch};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use tonic::transport::{Channel, Endpoint, Uri};

pub mod pb {
    tonic::include_proto!("hermod.node.v1");
}
use pb::{CallId, Done, Empty, Heard, Machine, RecordInput, RunRequest, Status, TerminalInput, TerminalOutput, node_client::NodeClient, run_event::Event};

/// How long a call that no node has seen waits for its node.
const CONNECT_WAIT: Duration = Duration::from_secs(15);
/// Kept from each end of a long output.
const KEEP: usize = 20_000;

#[derive(Clone, Default)]
pub struct Nodes(Arc<Mutex<HashMap<String, watch::Sender<Option<Link>>>>>);

#[derive(Clone)]
struct Link { channel: Channel, close: CancellationToken, about: Machine }

/// Reports when the connection it wraps is dropped, and fails once it is told to close: calls in progress hold on
/// to a channel, so forgetting it would not end them.
struct Watched<T>(T, #[allow(dead_code)] tokio_util::sync::DropGuard, Pin<Box<WaitForCancellationFutureOwned>>);
impl<T: AsyncRead + Unpin> AsyncRead for Watched<T> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, b: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        if self.2.as_mut().poll(cx).is_ready() { return Poll::Ready(Err(std::io::ErrorKind::ConnectionAborted.into())) }
        Pin::new(&mut self.0).poll_read(cx, b)
    }
}
impl<T: AsyncWrite + Unpin> AsyncWrite for Watched<T> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, b: &[u8]) -> Poll<std::io::Result<usize>> { Pin::new(&mut self.0).poll_write(cx, b) }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> { Pin::new(&mut self.0).poll_flush(cx) }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> { Pin::new(&mut self.0).poll_shutdown(cx) }
}

/// The start and the end of an output; what lies between is only counted.
#[derive(Default)]
pub struct Output { head: Vec<u8>, tail: Vec<u8>, total: usize }

impl Output {
    fn push(&mut self, mut data: &[u8]) {
        self.total += data.len();
        let room = (KEEP - self.head.len()).min(data.len());
        self.head.extend_from_slice(&data[..room]);
        data = &data[room..];
        self.tail.extend_from_slice(data);
        if self.tail.len() > 2 * KEEP { self.tail.drain(..self.tail.len() - KEEP); }
    }
    pub fn text(&self) -> String {
        let tail = &self.tail[self.tail.len().saturating_sub(KEEP)..];
        let left_out = self.total - self.head.len() - tail.len();
        if left_out == 0 { return String::from_utf8_lossy(&[&self.head, tail].concat()).into_owned() }
        format!("{}\n[... {left_out} bytes left out ...]\n{}", String::from_utf8_lossy(&self.head), String::from_utf8_lossy(tail))
    }
}

impl Nodes {
    fn entry(&self, name: &str) -> watch::Sender<Option<Link>> {
        self.0.lock().unwrap().entry(name.into()).or_insert_with(|| watch::channel(None).0).clone()
    }

    pub fn connected(&self) -> Vec<String> {
        self.0.lock().unwrap().iter().filter(|(_, c)| c.borrow().is_some()).map(|(n, _)| n.clone()).collect()
    }

    /// What a connected node said about itself.
    pub fn about(&self, name: &str) -> Option<Machine> { self.0.lock().unwrap().get(name)?.borrow().as_ref().map(|l| l.about.clone()) }

    /// Serve a connection the node opened, until it ends.
    pub async fn attach(&self, name: &str, io: impl AsyncRead + AsyncWrite + Send + Unpin + 'static) -> Result<()> {
        let (gone, close) = (CancellationToken::new(), CancellationToken::new());
        let mut io = Some(TokioIo::new(Watched(io, gone.clone().drop_guard(), Box::pin(close.clone().cancelled_owned()))));
        let once = tower::service_fn(move |_: Uri| {
            let io = io.take(); // never redialled: the node reconnects, not the core
            async move { io.ok_or_else(|| std::io::Error::other("node disconnected")) }
        });
        let channel = Endpoint::from_static("http://node")
            .http2_keep_alive_interval(Duration::from_secs(15)).keep_alive_timeout(Duration::from_secs(10)).keep_alive_while_idle(true)
            .connect_with_connector(once).await?;
        let about = tokio::time::timeout(CONNECT_WAIT, NodeClient::new(channel.clone()).about(Empty {})).await??.into_inner();
        let entry = self.entry(name);
        let mut current = entry.subscribe();
        if let Some(old) = entry.send_replace(Some(Link { channel, close, about })) { old.close.cancel() }
        current.mark_unchanged();
        tracing::info!(name, "node connected");
        tokio::select! {
            _ = gone.cancelled() => { entry.send_replace(None); tracing::info!(name, "node disconnected"); }
            _ = current.changed() => tracing::info!(name, "connection replaced or withdrawn"),
        }
        Ok(())
    }

    /// Drop the connection of a node that is no longer trusted.
    pub fn detach(&self, name: &str) { if let Some(c) = self.0.lock().unwrap().get(name) && let Some(l) = c.send_replace(None) { l.close.cancel() } }

    async fn channel(&self, name: &str) -> Channel {
        let mut rx = self.entry(name).subscribe();
        rx.wait_for(Option::is_some).await.expect("entries are never removed").clone().unwrap().channel
    }

    /// Run a call to its end, across any number of disconnects. `sent` says whether the node may already know it,
    /// which is stored before it does.
    pub async fn run(&self, node: &str, mut request: RunRequest, mut sent: bool, store: &Store, stop: &CancellationToken, output: impl Fn(&[u8])) -> Result<(Done, Output)> {
        let mut out = Output::default();
        let mut asked = false;
        loop {
            let channel = if sent {
                // It may be running, so nothing else can be said about it until its node is back. Unless the user stops waiting.
                tokio::select! {
                    c = self.channel(node) => c,
                    _ = async { stop.cancelled().await; tokio::time::sleep(CONNECT_WAIT).await } =>
                        return Ok((Done { status: Status::Lost.into(), error: format!("node {node} is not connected; the call may still be running there"), ..Default::default() }, out)),
                }
            } else {
                tokio::select! {
                    c = tokio::time::timeout(CONNECT_WAIT, self.channel(node)) => c.map_err(|_| anyhow!("node {node} is not connected; nothing was run"))?,
                    _ = stop.cancelled() => bail!("stopped before it started"),
                }
            };
            if !sent { store.sent(&request.call_id, true).await?; sent = true; }
            request.offset = out.total as u64;
            let mut client = NodeClient::new(channel).max_decoding_message_size(64 << 20);
            let ended = async {
                let mut stream = client.clone().run(request.clone()).await?.into_inner();
                loop {
                    let event = if stop.is_cancelled() && !asked {
                        client.cancel(CallId { call_id: request.call_id.clone() }).await?;
                        asked = true;
                        continue;
                    } else {
                        tokio::select! { e = stream.message() => e?, _ = stop.cancelled(), if !asked => continue }
                    };
                    match event.and_then(|e| e.event) {
                        Some(Event::Output(b)) => { out.push(&b); output(&b) }
                        Some(Event::Done(d)) => return Ok(d),
                        None => return Err(tonic::Status::unavailable("stream ended early")),
                    }
                }
            }.await;
            match ended {
                Ok(done) => return Ok((done, out)),
                Err(e) if e.code() == tonic::Code::InvalidArgument || e.code() == tonic::Code::Unimplemented => bail!("node {node}: {}", e.message()),
                Err(e) => { tracing::info!(node, call = request.call_id, "waiting for the node: {}", e.message()); asked = false; }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// An open terminal of a node: what is sent in, and what it shows.
    pub async fn terminal(&self, node: &str, input: tokio::sync::mpsc::Receiver<TerminalInput>) -> Result<tonic::Streaming<TerminalOutput>> {
        let link = self.entry(node).borrow().clone().ok_or_else(|| anyhow!("node {node} is not connected"))?;
        let input = futures_util::stream::unfold(input, async |mut rx| Some((rx.recv().await?, rx)));
        Ok(NodeClient::new(link.channel).terminal(input).await.map_err(|e| anyhow!("{}", e.message()))?.into_inner())
    }

    /// A recording on a node.
    pub async fn record(&self, node: &str, input: tokio::sync::mpsc::Receiver<RecordInput>) -> Result<tonic::Streaming<Heard>> {
        let link = self.entry(node).borrow().clone().ok_or_else(|| anyhow!("node {node} is not connected"))?;
        let input = futures_util::stream::unfold(input, async |mut rx| Some((rx.recv().await?, rx)));
        Ok(NodeClient::new(link.channel).record(input).await.map_err(|e| anyhow!("{}", e.message()))?.into_inner())
    }

    /// Best effort: an unreleased output is deleted by the node after a week.
    pub async fn release(&self, node: &str, call: &str) {
        let channel = self.entry(node).borrow().clone();
        if let Some(l) = channel { let _ = NodeClient::new(l.channel).release(CallId { call_id: call.into() }).await; }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_long_output_keeps_both_ends_and_counts_the_rest() {
        let mut o = Output::default();
        for i in 0..20_000 { o.push(format!("{i:05}\n").as_bytes()) }
        let t = o.text();
        assert!(t.starts_with("00000\n") && t.ends_with("19999\n") && t.contains("[... 80000 bytes left out ...]"), "{}", &t[19_990..20_060]);
        let mut o = Output::default();
        o.push(&[b'a'; KEEP]); o.push(b"b");
        assert_eq!(o.text().len(), KEEP + 1);
    }
}

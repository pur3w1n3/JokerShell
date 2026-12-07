//! 真实端口转发器（docs 02 §6.2）：本地(L) / 动态(D, SOCKS5) 用 direct-tcpip channel
//! + `copy_bidirectional`；远程(R) 用 `tcpip_forward` 向服务器注册监听。
//!
//! 远程转发的入站 channel（server 主动 open 的 forwarded-tcpip）由 jsh-ssh 的
//! `SshClient` Handler 回调 `server_channel_open_forwarded_tcpip` 接收并转到本地目标，
//! 因此 R 与 L/D 一样是完整数据通道；服务器拒绝 `tcpip_forward` 时会在状态中如实报错。

use std::collections::HashMap;
use std::sync::Arc;

use jsh_core::{DomainError, ForwardKind, ForwardRule, Result};
use jsh_ssh::{SshClientHandle, SshSession};
use russh::client::Handle;
use tokio::io::{copy_bidirectional, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::socks5::{
    connect_error_response, connect_success_response, greeting_response,
    no_acceptable_methods_response, parse_connect_request, SocksTarget,
};

/// 运行中的转发器句柄（持有取消令牌，drop 或 cancel 即停止）。
pub struct ForwarderHandle {
    pub id: u64,
    cancel: CancellationToken,
    kind: ForwardKind,
}

impl Drop for ForwarderHandle {
    fn drop(&mut self) {
        // 句柄被丢弃即视为停止该转发规则；必须显式触发令牌，
        // 否则 clone 进各任务/监听循环的令牌会使后台任务永远存活。
        self.cancel.cancel();
    }
}

impl ForwarderHandle {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
    pub fn kind(&self) -> ForwardKind {
        self.kind
    }
}

/// 远程转发的唯一所有权记录（按规则 id 索引）。
#[derive(Debug, Clone)]
struct RemoteForwardRecord {
    host: String,
    port: u32,
    target: String,
}

/// 转发器管理器：持有 SSH client 句柄，启动/停止 L/D/R 转发。
pub struct Forwarder {
    handle: Arc<Handle<SshClientHandle>>,
    /// 与 SshClient Handler 共享的映射：远端监听端口 → 本地目标 host:port。
    /// 该 HashMap 的类型由 jsh-ssh 侧固定（Handler 按 connected_port 查询），
    /// 本 crate 不能改动，因此另用 `remote_owners` 做唯一 id 归属管理。
    remote_forwards: Arc<std::sync::RwLock<HashMap<u32, String>>>,
    /// 本 Forwarder 拥有的远程转发：唯一规则 id → 注册详情。
    remote_owners: Arc<RwLock<HashMap<u64, RemoteForwardRecord>>>,
    next_id: RwLock<u64>,
    active: RwLock<Vec<Arc<ForwarderHandle>>>,
}

impl Forwarder {
    pub fn new(session: &SshSession) -> Self {
        Self {
            handle: session.client_handle(),
            remote_forwards: session.remote_forwards.clone(),
            remote_owners: Arc::new(RwLock::new(HashMap::new())),
            next_id: RwLock::new(1),
            active: RwLock::new(Vec::new()),
        }
    }

    /// 按规则类型启动转发，返回句柄。
    pub async fn start(&self, rule: ForwardRule) -> Result<Arc<ForwarderHandle>> {
        let id = {
            let mut n = self.next_id.write().await;
            let id = *n;
            *n += 1;
            id
        };
        let cancel = CancellationToken::new();
        let handle = Arc::new(ForwarderHandle {
            id,
            cancel: cancel.clone(),
            kind: rule.kind,
        });

        match rule.kind {
            ForwardKind::Local => {
                self.start_local(&rule.listen, &rule.target, cancel).await?;
            }
            ForwardKind::Dynamic => {
                self.start_dynamic(&rule.listen, cancel).await?;
            }
            ForwardKind::Remote => {
                self.start_remote(id, &rule.listen, &rule.target, cancel)
                    .await?;
            }
        }
        {
            // 已停止的规则不再留在活跃表里（否则 active_count 只增不减）。
            let mut active = self.active.write().await;
            active.retain(|h| !h.is_cancelled());
            active.push(handle.clone());
        }
        info!("转发规则 #{id} 已启动: {:?}", rule.kind);
        Ok(handle)
    }

    /// 本地转发：监听本地 listen，每个连接开 direct-tcpip 到 target。
    async fn start_local(
        &self,
        listen: &str,
        target: &str,
        cancel: CancellationToken,
    ) -> Result<()> {
        let listener = TcpListener::bind(listen).await.map_err(|e| {
            DomainError::network("forward", format!("监听 {listen} 失败: {e}"), true)
        })?;
        let handle = self.handle.clone();
        let target = target.to_string();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let (stream, _) = match accepted {
                            Ok(v) => v,
                            Err(e) => { warn!("本地转发 accept 失败: {e}"); break; }
                        };
                        let handle = handle.clone();
                        let target = target.clone();
                        // 取消令牌必须传入已建立的连接，否则 stop 只关监听端口，
                        // 存活的隧道会一直转发（资源泄漏）。
                        let conn_cancel = cancel.clone();
                        tokio::spawn(async move {
                            if let Err(e) = relay_local(handle, stream, &target, conn_cancel).await {
                                warn!("本地转发 relay 失败: {e}");
                            }
                        });
                    }
                }
            }
        });
        Ok(())
    }

    /// 动态转发（SOCKS5）：监听本地 listen，解析 CONNECT 请求取目标地址。
    async fn start_dynamic(&self, listen: &str, cancel: CancellationToken) -> Result<()> {
        let listener = TcpListener::bind(listen).await.map_err(|e| {
            DomainError::network("forward", format!("监听 {listen} 失败: {e}"), true)
        })?;
        let handle = self.handle.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let (mut stream, _) = match accepted {
                            Ok(v) => v,
                            Err(e) => { warn!("SOCKS5 accept 失败: {e}"); break; }
                        };
                        let handle = handle.clone();
                        let conn_cancel = cancel.clone();
                        tokio::spawn(async move {
                            if let Err(e) = relay_socks5(handle, &mut stream, conn_cancel).await {
                                warn!("SOCKS5 relay 失败: {e}");
                            }
                        });
                    }
                }
            }
        });
        Ok(())
    }

    /// 远程转发：请求远端服务器监听 listen（入站 channel 处理需 Handler 配合）。
    async fn start_remote(
        &self,
        id: u64,
        listen: &str,
        target: &str,
        cancel: CancellationToken,
    ) -> Result<()> {
        let (host, port_str) = listen
            .rsplit_once(':')
            .ok_or_else(|| DomainError::user("远程监听地址格式应为 host:port"))?;
        let port: u32 = port_str
            .parse()
            .map_err(|_| DomainError::user("远程监听端口无效"))?;
        if target.trim().is_empty() {
            return Err(DomainError::user("远程转发需要本地目标 host:port"));
        }
        // 共享映射只能以 port 为键：检查与登记必须在同一临界区完成，
        // 否则两个并发的 start_remote 会同时通过检查并互相覆盖。
        {
            let mut owners = self.remote_owners.write().await;
            let mut forwards = self.remote_forwards.write().unwrap();
            if owners.values().any(|r| r.port == port) || forwards.contains_key(&port) {
                return Err(DomainError::user(format!(
                    "远程监听端口 {port} 已被其他转发规则占用"
                )));
            }
            // 先登记唯一 id 所有权，再注册共享映射与服务器监听
            //（避免入站请求早于映射到达）。
            owners.insert(
                id,
                RemoteForwardRecord {
                    host: host.to_string(),
                    port,
                    target: target.to_string(),
                },
            );
            forwards.insert(port, target.to_string());
        }
        if let Err(e) = self.handle.tcpip_forward(host, port).await {
            self.remote_forwards.write().unwrap().remove(&port);
            self.remote_owners.write().await.remove(&id);
            return Err(DomainError::network(
                "forward",
                format!("注册远程转发失败: {e}"),
                true,
            ));
        }
        // 停止时撤销服务器监听并清理映射（只清理本规则拥有的那一条记录）。
        let handle = self.handle.clone();
        let forwards = self.remote_forwards.clone();
        let owners = self.remote_owners.clone();
        tokio::spawn(async move {
            cancel.cancelled().await;
            let record = owners.write().await.remove(&id);
            let Some(record) = record else {
                return;
            };
            let _ = handle.cancel_tcpip_forward(&record.host, port).await;
            let mut map = forwards.write().unwrap();
            // 仅当共享映射仍属于本规则时才删除，避免误删其他规则写入的值。
            if map.get(&port).map(String::as_str) == Some(record.target.as_str()) {
                map.remove(&port);
            }
        });
        Ok(())
    }

    pub async fn stop_all(&self) {
        let mut active = self.active.write().await;
        for h in active.iter() {
            h.cancel();
        }
        // 句柄已停止：清空列表，避免 active_count 长期虚高。
        active.clear();
    }

    pub async fn active_count(&self) -> usize {
        self.active
            .read()
            .await
            .iter()
            .filter(|h| !h.is_cancelled())
            .count()
    }
}

/// 本地转发单次连接：开 direct-tcpip channel 并双向拷贝。
async fn relay_local(
    handle: Arc<Handle<SshClientHandle>>,
    stream: TcpStream,
    target: &str,
    cancel: CancellationToken,
) -> Result<()> {
    let (host, port_str) = target
        .rsplit_once(':')
        .ok_or_else(|| DomainError::user("目标地址格式应为 host:port"))?;
    let port: u32 = port_str
        .parse()
        .map_err(|_| DomainError::user("目标端口无效"))?;
    let channel = handle
        .channel_open_direct_tcpip(host, port, "127.0.0.1", 0)
        .await
        .map_err(|e| {
            DomainError::network("forward", format!("打开 direct-tcpip 失败: {e}"), true)
        })?;
    let mut remote = channel.into_stream();
    let mut local = stream;
    tokio::select! {
        _ = cancel.cancelled() => {
            // 主动关闭两端，使 copy 另一侧立即收到 EOF 并退出。
            let _ = local.shutdown().await;
            let _ = remote.shutdown().await;
        }
        res = copy_bidirectional(&mut local, &mut remote) => {
            res.map_err(|e| DomainError::network("forward", format!("双向拷贝失败: {e}"), true))?;
        }
    }
    Ok(())
}

/// SOCKS5 握手（greeting + CONNECT 请求）。
/// 成功时返回目标地址；任何失败都会向客户端写回对应 REP 的应答（认证阶段用 0xFF）。
/// 该函数不触碰 SSH 通道，便于单元测试；成功应答由调用方在通道建立后才发送。
async fn socks5_handshake<S>(stream: &mut S) -> Result<SocksTarget>
where
    S: AsyncReadExt + AsyncWriteExt + Unpin,
{
    // 1. 读 greeting（VER NMETHODS METHODS...）
    let mut greeting = [0u8; 2];
    stream
        .read_exact(&mut greeting)
        .await
        .map_err(|e| DomainError::protocol("socks5", format!("读取 greeting 失败: {e}")))?;
    let nmethods = greeting[1] as usize;
    let mut methods = vec![0u8; nmethods];
    stream
        .read_exact(&mut methods)
        .await
        .map_err(|e| DomainError::protocol("socks5", format!("读取方法列表失败: {e}")))?;
    // 仅当客户端提供无认证方式时才接受（否则明确报错，不静默假定）。
    if !methods.contains(&0x00) {
        let _ = stream.write_all(&no_acceptable_methods_response()).await;
        return Err(DomainError::protocol("socks5", "客户端未提供无认证方式"));
    }
    stream
        .write_all(&greeting_response())
        .await
        .map_err(|e| DomainError::protocol("socks5", format!("发送 greeting 响应失败: {e}")))?;

    // 2. 读 CONNECT 请求头（先读 4 字节确定地址类型与长度）。
    let mut head = [0u8; 4];
    stream
        .read_exact(&mut head)
        .await
        .map_err(|e| DomainError::protocol("socks5", format!("读取 CONNECT 头失败: {e}")))?;
    // 域名目标需要先读 1 字节长度，再读「域名正文 + 2 字节端口」；
    // IPv4/IPv6 则直接读「固定长度地址 + 2 字节端口」。
    let mut pkt = Vec::with_capacity(4 + 1 + 255 + 2);
    pkt.extend_from_slice(&head);
    match head[3] {
        0x01 => {
            let mut rest = vec![0u8; 4 + 2];
            stream
                .read_exact(&mut rest)
                .await
                .map_err(|e| DomainError::protocol("socks5", format!("读取目标地址失败: {e}")))?;
            pkt.extend_from_slice(&rest);
        }
        0x04 => {
            let mut rest = vec![0u8; 16 + 2];
            stream
                .read_exact(&mut rest)
                .await
                .map_err(|e| DomainError::protocol("socks5", format!("读取目标地址失败: {e}")))?;
            pkt.extend_from_slice(&rest);
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream
                .read_exact(&mut len)
                .await
                .map_err(|e| DomainError::protocol("socks5", format!("读取域名长度失败: {e}")))?;
            pkt.extend_from_slice(&len);
            let mut rest = vec![0u8; len[0] as usize + 2];
            stream
                .read_exact(&mut rest)
                .await
                .map_err(|e| DomainError::protocol("socks5", format!("读取域名与端口失败: {e}")))?;
            pkt.extend_from_slice(&rest);
        }
        _ => {
            // ATYP 不支持：回 0x08（address type not supported）。
            let _ = stream.write_all(&connect_error_response(0x08)).await;
            return Err(DomainError::protocol("socks5", "未知地址类型"));
        }
    }
    let target: SocksTarget = match parse_connect_request(&pkt) {
        Ok(t) => t,
        Err(e) => {
            let _ = stream.write_all(&connect_error_response(0x08)).await;
            return Err(e);
        }
    };
    Ok(target)
}

/// SOCKS5 单次连接：握手 → 解析 CONNECT → direct-tcpip → 双向拷贝。
async fn relay_socks5(
    handle: Arc<Handle<SshClientHandle>>,
    stream: &mut TcpStream,
    cancel: CancellationToken,
) -> Result<()> {
    // 1. 握手与请求解析（失败应答已由握手函数写回）。
    let target = socks5_handshake(stream).await?;
    // 直接从解析结果取 host/port：IPv6 用标准文本形式，避免字符串切分出错。
    let (host, port) = match target {
        SocksTarget::IpV4(ip, p) => (format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]), p as u32),
        SocksTarget::Domain(d, p) => (d, p as u32),
        SocksTarget::IpV6(ip, p) => (std::net::Ipv6Addr::from(ip).to_string(), p as u32),
    };

    // 2. 必须先建立 direct-tcpip，成功后再回成功应答；失败则回 REP=0x05。
    //    旧实现先回成功再开通道，导致目标不可达时客户端收到假成功且数据丢失。
    let channel = match handle
        .channel_open_direct_tcpip(host, port, "127.0.0.1", 0)
        .await
    {
        Ok(channel) => channel,
        Err(e) => {
            let _ = stream.write_all(&connect_error_response(0x05)).await;
            return Err(DomainError::network(
                "forward",
                format!("打开 direct-tcpip 失败: {e}"),
                true,
            ));
        }
    };
    stream
        .write_all(&connect_success_response())
        .await
        .map_err(|e| DomainError::protocol("socks5", format!("发送 CONNECT 成功响应失败: {e}")))?;

    // 3. 双向拷贝；取消时主动关闭两端。
    let mut remote = channel.into_stream();
    tokio::select! {
        _ = cancel.cancelled() => {
            let _ = stream.shutdown().await;
            let _ = remote.shutdown().await;
        }
        res = copy_bidirectional(stream, &mut remote) => {
            res.map_err(|e| DomainError::network("forward", format!("双向拷贝失败: {e}"), true))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn parse_host_port() {
        let rule = ForwardRule {
            kind: ForwardKind::Local,
            listen: "127.0.0.1:8080".into(),
            target: "10.0.0.5:80".into(),
            session_id: jsh_core::SessionId(1),
            auto_reconnect: false,
        };
        assert!(rule.listen.rsplit_once(':').is_some());
        assert!(rule.target.rsplit_once(':').is_some());
    }

    /// 握手阶段只回 greeting 选择，绝不提前发送 CONNECT 成功应答。
    #[tokio::test]
    async fn socks5_handshake_does_not_reply_success_early() {
        let (mut client, mut server) = tokio::io::duplex(1024);
        let server_task = tokio::spawn(async move { socks5_handshake(&mut server).await });

        client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut greeting = [0u8; 2];
        client.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [0x05, 0x00]);

        client
            .write_all(&[0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1, 0, 80])
            .await
            .unwrap();
        let target = server_task.await.unwrap().unwrap();
        assert_eq!(target, SocksTarget::IpV4([127, 0, 0, 1], 80));

        // 握手结束后不应有任何额外字节（成功应答由 relay 在建 channel 后发送）。
        let mut extra = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_millis(100), client.read(&mut extra))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(n, 0, "握手阶段不得提前发送 CONNECT 应答");
    }

    #[tokio::test]
    async fn socks5_handshake_rejects_no_auth_with_0xff() {
        let (mut client, mut server) = tokio::io::duplex(1024);
        let server_task = tokio::spawn(async move { socks5_handshake(&mut server).await });

        // 只提供 0x02（用户名/密码），服务器不支持 → 0xFF。
        client.write_all(&[0x05, 0x01, 0x02]).await.unwrap();
        let mut reply = [0u8; 2];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [0x05, 0xFF]);
        assert!(server_task.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn socks5_handshake_rejects_unknown_atyp_with_rep_08() {
        let (mut client, mut server) = tokio::io::duplex(1024);
        let server_task = tokio::spawn(async move { socks5_handshake(&mut server).await });

        client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut greeting = [0u8; 2];
        client.read_exact(&mut greeting).await.unwrap();

        client.write_all(&[0x05, 0x01, 0x00, 0x09]).await.unwrap();
        let mut reply = [0u8; 10];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply[0], 0x05);
        assert_eq!(reply[1], 0x08);
        assert!(server_task.await.unwrap().is_err());
    }
}

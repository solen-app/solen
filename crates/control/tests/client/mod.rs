//! 控制协议的客户端：协议的测试与真实应用的验收共用。

use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

/// 最多多久没有消息：网络慢时，下载网页视频的组件几分钟才有下一条进展。
const QUIET: Duration = Duration::from_secs(5 * 60);

pub struct Client {
    pub socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next: i64,
    /// 等答复时收到的通知：方法与参数
    pub notices: Vec<(String, Value)>,
}

impl Client {
    pub async fn connect(address: &str) -> Client {
        let (socket, _) = connect_async(address).await.unwrap();
        let mut client = Client {
            socket,
            next: 1,
            notices: Vec::new(),
        };
        let hello = client.receive().await.unwrap();
        assert_eq!(
            (&hello["method"], &hello["params"]["protocol"]),
            (&json!("hello"), &json!(1))
        );
        client
    }

    /// 下一条消息；断开了为 None。
    pub async fn receive(&mut self) -> Option<Value> {
        let message = tokio::time::timeout(QUIET, self.socket.next())
            .await
            .expect("一直没有消息");
        match message {
            Some(Ok(Message::Text(text))) => Some(serde_json::from_str(&text).unwrap()),
            Some(Ok(Message::Close(_)) | Err(_)) | None => None,
            Some(Ok(other)) => panic!("意外的消息 {other:?}"),
        }
    }

    pub async fn send(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next;
        self.next += 1;
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.socket
            .send(Message::Text(request.to_string().into()))
            .await
            .unwrap();
        id
    }

    /// 发请求并等答复；错误为它的 `message`。
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.send(method, params).await;
        loop {
            let message = self.receive().await.expect("连接断开了");
            if message["id"] == id {
                return match message.get("error") {
                    Some(error) => Err(error["message"].as_str().unwrap().to_owned()),
                    None => Ok(message["result"].clone()),
                };
            }
            self.notices.push(notice(message));
        }
    }

    /// 等到满足 `wanted` 的通知。
    pub async fn until(&mut self, wanted: impl Fn(&str, &Value) -> bool) -> Value {
        loop {
            let (method, params) = if self.notices.is_empty() {
                notice(self.receive().await.expect("连接断开了"))
            } else {
                self.notices.remove(0)
            };
            if wanted(&method, &params) {
                return params;
            }
        }
    }
}

fn notice(message: Value) -> (String, Value) {
    (
        message["method"].as_str().unwrap().to_owned(),
        message["params"].clone(),
    )
}

//! Opens tunnels by hand.

use std::net::Ipv4Addr;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Via {
    Connect,
    Socks5,
}

/// Opens a tunnel through the listener at `proxy`, or says how it was refused.
pub async fn open(
    via: Via,
    proxy: (&str, u16),
    (host, port): (&str, u16),
) -> Result<TcpStream, u16> {
    let mut stream = TcpStream::connect(proxy).await.unwrap();
    let code = match via {
        Via::Connect => {
            let request = format!("CONNECT {host}:{port} HTTP/1.1\r\n\r\n");
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut answer = Vec::new();
            while !answer.ends_with(b"\r\n\r\n") {
                answer.push(stream.read_u8().await.unwrap());
            }
            let answer = String::from_utf8(answer).unwrap();
            let status = answer.split(' ').nth(1).unwrap().parse().unwrap();
            if status == 200 { 0 } else { status }
        }
        Via::Socks5 => {
            stream.write_all(&[5, 1, 0]).await.unwrap();
            stream.read_exact(&mut [0; 2]).await.unwrap();
            let address = match host.parse::<Ipv4Addr>() {
                Ok(ip) => [&[1][..], &ip.octets()].concat(),
                Err(_) => [&[3, host.len() as u8][..], host.as_bytes()].concat(),
            };
            let request = [&[5, 1, 0][..], &address, &port.to_be_bytes()].concat();
            stream.write_all(&request).await.unwrap();
            let mut answer = [0; 10];
            stream.read_exact(&mut answer).await.unwrap();
            answer[1].into()
        }
    };
    if code == 0 { Ok(stream) } else { Err(code) }
}

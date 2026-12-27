# quantus-connector

**내 코드와 AI에게 계좌를 보여 주되, 주문은 못 하게 합니다.**

`quantus-connector`는 국내 증권사와 글로벌 코인 거래소를 하나로 잇는 Rust 라이브러리입니다. 기본으로 받는
`Broker<ReadOnly>`에는 주문 기능이 아예 없습니다. 실수로 주문 코드를 넣으면 실행되기 전에 컴파일이 멈춥니다.

[English](README.md) · [보안](SECURITY.md) · [기여하기](CONTRIBUTING.md)

이 저장소는 퀀터스의 비공개 원본에서 추출한 독립 빌드입니다.

> **현재 0.1이며 crates.io에는 아직 올리지 않았습니다.** 계좌 조회와, 내 컴퓨터 안의 시험 서버로 주문 흐름을
> 점검하는 데 쓸 수 있습니다. Hyperliquid, GRVT 테스트넷, NH 공식 모의 서버를 빼면 주문 클라이언트는 내 컴퓨터나
> 모의 주소에만 연결됩니다.

## 직접 확인해 보세요

이 코드는 컴파일됩니다.

```rust
use quantus_connector::{Broker, ConfirmedIntent, WriteCapable, WritePermit};

fn place(broker: &Broker<WriteCapable>, permit: WritePermit, intent: ConfirmedIntent) {
    let _ = broker.place_order(permit, intent);
}
```

타입 하나만 `ReadOnly`로 바꾸면 컴파일되지 않습니다.

```rust,compile_fail,E0599
use quantus_connector::{Broker, ConfirmedIntent, ReadOnly, WritePermit};

fn place(broker: &Broker<ReadOnly>, permit: WritePermit, intent: ConfirmedIntent) {
    let _ = broker.place_order(permit, intent);
    //             ^^^^^^^^^^^ error[E0599]: no method named `place_order` found
}
```

두 코드는 CI에서 매번 검사합니다. 두 번째 코드가 컴파일되면 빌드가 실패합니다.

## 바로 시작하기

```sh
# 워크스페이스 루트에서 실행하세요
cargo run --locked -p quantus-connector --example readonly_compile_safety   # 키도 네트워크도 필요 없습니다
cargo test --locked -p quantus-connector --doc
```

바이낸스 현물 테스트넷 잔고를 읽는 코드입니다.

```rust,no_run
use std::time::Duration;

use qb_types::{
    time::{Deadline, SystemClock},
    Observed, Secret,
};
use quantus_connector::{
    BinanceConfig, BinanceCredentials, Broker, BrokerConfig, Market, Mode, Product, Scope, Venue,
};

async fn show_balance(key: String, secret: String) -> Result<(), Box<dyn std::error::Error>> {
    let config = BinanceConfig::new(BinanceCredentials::new(Secret::new(key), Secret::new(secret)))
        .with_spot_base_url("https://testnet.binance.vision")
        .with_approved_external_read_hosts(true); // 기본값은 꺼짐
    let broker = Broker::read_only(BrokerConfig::new().with_binance(config))?;

    let scope = Scope {
        venue: Venue::Binance,
        account_ref: "my-testnet".to_owned(),
        market: Market::Crypto,
        product: Product::Spot,
        mode: Mode::Demo,
        request_id: "balance-1".to_owned(),
    };
    let deadline = Deadline::after(Duration::from_secs(5)).ok_or("deadline overflow")?;

    match broker.balances(&scope, &SystemClock, deadline).await? {
        Observed::Known(balance) => println!("자산 {}개", balance.entries.len()),
        // 응답이 깨졌거나 일부만 오면 잔고 0으로 보여 주지 않습니다.
        Observed::Unknown { reason } => println!("확인 불가 ({reason})"),
    }
    Ok(())
}
```

## 연결되는 곳

| | 증권사·거래소 | 시작점 |
|---|---|---|
| 국내 증권사 | 한국투자(KIS), DB, NH, KB, 메리츠(Meritz), 키움(Kiwoom), LS, 토스 | `Broker` |
| 글로벌 코인 | Binance, Bitget, Bybit, OKX, Hyperliquid, GRVT | `Broker` |
| 국내 코인 | 업비트(Upbit), 빗썸(Bithumb), 코빗(Korbit) | `UpbitReadClient`, `BithumbReadClient`, `KorbitReadClient` |
| 미리보기 | IBKR, Saxo, DigitalX | 각각의 조회 클라이언트 |

되는 기능은 곳마다 다릅니다. 예를 들어 `Broker::quote`는 OKX 시세를 읽지 못합니다. 안 되는 기능을 부르면 이유가 담긴
오류가 돌아옵니다. MCP 기본 목록에는 8곳이 나옵니다. `get_capabilities`에 특정 거래처를 지정하면 시장과 상품별로 지원하는 기능을 확인할 수 있습니다.

## 주문을 막는 구조

```text
               내 코드 / AI (MCP)
                        │
        ┌───────────────┴────────────────┐
        ▼                                ▼
 Broker<ReadOnly>                거래소별 주문 클라이언트
 시세, 잔고,                              │
 보유 종목, 주문 내역        1. 정책과 승인이 주문 내용과 일치
        │                  2. 장부에 먼저 기록: 의도 하나에 요청 하나
        │                  3. ALLOW_REAL_ORDERS (기본값 false)*
        │                  4. 정해 둔 주소에만 연결
        ▼                                ▼
  ReadRetry 클라이언트             NoRetry 클라이언트
  (조회만 제한적으로 재시도)       (한 번만 보내고 재시도 없음)
        └───────────────┬────────────────┘
                        ▼
                  증권사 / 거래소
```

\* Hyperliquid 주문 클라이언트와 GRVT·Hyperliquid 터미널 서버가 각각 이 값을 확인합니다. 이 설정은 해당 관문에만 적용됩니다. 다른 주문 클라이언트는 실거래
주소 자체가 허용 목록에 없습니다.

- **컴파일 단계.** `Broker<ReadOnly>`에는 `place_order`와 `cancel_order`가 없습니다. `WritePermit`과
  `ConfirmedIntent`는 라이브러리 밖에서 만들거나 복제할 수 없습니다. 0.1에서는 `Broker<WriteCapable>`을 얻을 방법이
  없고, 그 주문 메서드도 `WriteDisabled`를 돌려줍니다.
- **기본값은 `ALLOW_REAL_ORDERS=false`입니다.** 앞뒤 공백을 뺀 뒤 GRVT·Hyperliquid 터미널 서버는
  `1`만, Hyperliquid 어댑터의 `HlFeatureGate::from_flag_values`는 대소문자를 구분하지 않고 `true`만
  허용합니다. 그 밖의 값이나 빈 설정은 각 관문을 닫아 둡니다. 이 설정 하나만으로 실주문을 보낼 수 없습니다.
- **주문 하나에 요청 하나.** 주문은 재시도하지 않습니다. 결과가 분명하지 않으면 «모름»으로 기록하고, 주문을 다시 조회해
  확정합니다.
- **모르는 값은 0이 아닙니다.** 응답이 앞뒤가 맞지 않거나 일부가 빠지면 이유와 함께 `Observed::Unknown`을 돌려줍니다.
  금액은 오차 없는 십진수로 다룹니다.

### Hyperliquid는 메인넷까지 연결될 수 있습니다

실제 주문을 보낼 수 있는 곳은 Hyperliquid 하나입니다. `allow_real_orders`, `allow_mainnet_live`,
`allow_mainnet_signing`, 외부 주소 허용, 빌더 설정을 직접 켜고 정책·승인·장부까지 갖춰야 합니다. 기본값은 모두 꺼져
있거나 비어 있습니다. 실제 돈으로 거래할 생각이 아니라면 그대로 두세요.

## AI에 연결하기

`McpServer::new`는 `Broker<ReadOnly>`만 받습니다. 주문할 수 있는 브로커를 넣으면 컴파일되지 않습니다. 시세, 잔고, 보유
종목, 주문 내역을 읽는 도구만 있고 주문 도구는 없습니다. 별도로 제공하는 GRVT·Hyperliquid 터미널 서버에는 주문 도구가
있습니다. 테스트넷 전용이고 기본값은 모의 실행입니다. 조회 전용 프로그램에는 이 서버를 연결하지 마세요.

## 구성

| 크레이트 | 역할 |
|---|---|
| `quantus-connector` | 브로커 핸들, 거래소별 연결, 주문 관문, MCP 서버 |
| `qb-http-client` | 제한적으로 재시도하는 조회용, 재시도 없는 주문용 HTTP 클라이언트 |
| `qb-types` | 금액, 시각, 제한 시간, `Secret`, `Observed` |

```sh
cargo test --workspace --locked   # 네트워크와 키가 필요 없습니다
```

## 알아두실 점

독립적으로 만든 프로젝트이며, 여기 적힌 증권사·거래소와 제휴하거나 보증을 받지 않았습니다. 각 이름의 권리는 해당 회사에
있습니다. 이 라이브러리는 소프트웨어이며 투자 권유가 아닙니다. 키 관리, 주문 결과, 각 회사의 API 약관 준수는 사용자
책임입니다.

## 라이선스

[MIT](LICENSE-MIT)와 [Apache-2.0](LICENSE-APACHE) 중 원하는 쪽을 고르시면 됩니다.

SDK 시험 데이터의 출처와 이용 조건은 [타사 고지](THIRD_PARTY_NOTICES.md)를 참고하세요.

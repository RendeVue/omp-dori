<p align="center">
  <img src="docs/cataly-portrait.webp" width="320" alt="Cataly 초상">
</p>

<h1 align="center">Cataly</h1>

<p align="center">
  <strong>채팅에 한 번 말하면, 내 컴퓨터의 내 OMP가 합니다. 위험한 일은 내 말을 기다립니다.</strong>
</p>

<p align="center">
  Cataly는 내 <a href="https://omp.sh">OMP</a>를 Discord에 올려 주는 작은 프로그램 하나입니다.
  한 번 말하면 내 컴퓨터에서 돌고, 위험한 일은 내 말을 기다립니다.
  Telegram과 Slack에서도 됩니다.
</p>

<p align="center">
  <a href="https://github.com/vntrevx/Cataly/releases/latest"><img alt="최신 릴리스" src="https://img.shields.io/github/v/release/vntrevx/Cataly?label=release&labelColor=2b2d33&color=c8102e"></a>
  <a href="https://www.npmjs.com/package/cataly"><img alt="npm" src="https://img.shields.io/npm/v/cataly?label=npm&labelColor=2b2d33&color=8b9099"></a>
  <a href="https://omp.sh"><img alt="OMP 19.1.1 이상" src="https://img.shields.io/badge/omp-%E2%89%A519.1.1-8b9099?labelColor=2b2d33"></a>
  <a href="LICENSE"><img alt="라이선스: MIT" src="https://img.shields.io/badge/license-MIT-8b9099?labelColor=2b2d33"></a>
</p>

<p align="center">
  <a href="https://cataly.dev/ko/"><strong>웹사이트</strong></a> ·
  <a href="#시작하기"><strong>시작하기</strong></a> ·
  <a href="#작동-방식"><strong>작동 방식</strong></a> ·
  <a href="#평소-사용"><strong>평소 사용</strong></a> ·
  <a href="#도움"><strong>도움</strong></a>
</p>

<p align="center">
  <a href="README.md">English</a> · <strong>한국어</strong>
</p>

## 할 수 있는 것

- **승인·질문 카드.** OMP가 권한을 물으면 Discord에 버튼 카드가 뜹니다. Cataly가 고를 것을
  물으면 질문 카드가 뜨고, 여기에는 글로 답해도 됩니다. 내가 누르거나 답한 것만 인정됩니다.
- **`#cataly-ops` 상황판.** 스스로 갱신되는 메시지 하나에 서버 부하, 돌고 있는 세션, 제공자
  사용량, 작업 상태가 보입니다.
- **음성 통화.** Discord 음성 채널에서 Cataly와 말로 대화합니다. 하루 시간과 비용 한도가 있습니다.
- **SSH로 다른 PC.** 내가 가진 다른 컴퓨터에서 일을 돌립니다. 호스트 키로 고정하고, 그 컴퓨터가
  꺼져 있으면 기다렸다가 돌아오면 이어 갑니다.
- **내 일 챙기기.** GitHub 저장소와 PR, 제공자 한도, 홈 백업, 명령으로 확인하는 새 메일, 상태
  점검. 알아둘 만한 것만 올립니다.
- **서명된 프로그램 하나.** 실행 파일 하나를 설치할 때 서명으로 확인하고, 순서대로 업데이트하며,
  새 버전이 응답하지 않으면 되돌립니다.
- **OMP 그대로.** Cataly는 고치지 않은 OMP를 그대로 씁니다. OMP 업데이트가 그대로 오고, 새 OMP
  릴리스마다 Cataly와 맞는지 테스트합니다.
- **끝은 확인한 뒤에.** 따로 도는 세션의 일은 Cataly가 돌린 검사와, 확인하지 못한 것의 목록과 함께
  돌아옵니다.

## 전화

막힌 질문에 답이 없으면 Cataly가 전화를 겁니다. 먼저 채팅에서 묻고, 정해 둔 시간(기본 30분,
`0s`로 정하면 바로)동안 답이 없을 때만 걸며, 그 방에 답을 쓰면 전화는 취소됩니다. 답이 없으면
일이 멈추는 질문, 예를 들어 배포 직전의 릴리스 승인이나 결제 확인 때 겁니다. 진행 보고, 완료
알림, 소식 때문에는 걸지 않습니다.

- 사용자 본인의 Twilio 계정(한국에서는 070 번호를 쓰는 한국AI통신이 낫습니다)과 OpenAI GPT-Live로 겁니다. 통화 시간대를 직접 정하며, 걸지 않는
  시간과 정말 급할 때만 거는 시간이 있습니다.
- Twilio는 통화 사이에 아무것도 돌지 않습니다. 통화마다 로컬 리스너와 `cloudflared` 퀵 터널을 열고 끝나면
  둘 다 닫습니다. 한국AI통신은 둘 다 필요 없고, 모든 연결이 내 컴퓨터에서 밖으로 나갑니다. `inbound = true`면
  Cataly가 070 회선을 잡고 있다가 주인님이 거는 전화를 받습니다.
- Cataly가 먼저 끊지 않습니다. 끝낼 때는 말씀하시거나 직접 끊으세요.
- 요청하시면 다른 사람에게 심부름 전화도 겁니다. 항상 주인님의 AI 비서라고 밝히고, 조용한 시간대,
  짧은 시간 제한, 하루 횟수 한도를 지킵니다. 스스로 걸지는 않습니다.
- 기록은 내 컴퓨터에만 남고 기본 30일 뒤 지웁니다. 음성은 녹음하지 않습니다.
- 기본값은 꺼짐입니다. Cataly에게 "전화 오게 세팅해줘"라고 하면 시간대, 키, 번호를 묻습니다.
  브라우저로 계정 준비까지 맡길 수도 있고, 돈이 드는 단계마다 먼저 묻습니다.

통화에는 두 제공자 모두 비용이 듭니다. 설정, 요금, 개인정보, 되돌리는 방법은
[전화 문서](docs/phone.md)(영문)를 보세요.

## 작동 방식

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/flow.ko-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="docs/flow.ko-light.svg">
  <img src="docs/flow.ko-light.svg" width="100%" alt="다이어그램: Discord와 내 컴퓨터의 한 프로세스인 Cataly 허브가 이어지고, 허브가 내 OMP 세션을 돌리며 승인 카드, 상황판, 음성 통화, 다른 PC를 더합니다.">
</picture>

1. **Discord에 씁니다.** 설정 후 홈 방은 `#cataly`입니다. 내 컴퓨터에서 한 프로세스로 도는
   Cataly 허브는 내 글만 요청으로 받습니다.
2. **내 OMP가 일합니다.** Cataly는 오래 이어지는 OMP 세션 하나로 답합니다. 대부분은 직접 하고,
   나란히 할 부분은 OMP 자체 서브에이전트로 나눕니다. 스레드를 따로 원하는 일, 다른 PC가 필요한 일,
   재시작을 넘어 오래 가는 일은 자기 스레드를 가진 별도 작업 세션이 맡고, 편집에 필요하면 worktree도
   따로 씁니다.
3. **결과가 돌아옵니다.** 답, 파일, 스크린샷이 방이나 스레드로 옵니다. 돌던 세션은 재시작과
   업데이트 뒤에 이어지고, 일시 정지한 세션은 계속하라고 할 때까지 멈춰 있습니다.

## 통제권은 사용자에게

- Cataly는 사용자의 계정, OMP, 권한으로 일합니다. 사용자의 말 한마디면 됩니다. 한 번 말하면 다시
  묻지 않고 실행합니다. 스스로는 돈을 쓰거나, 지우거나, 공개하거나, 머지하거나, 배포하지 않습니다.
  사용자가 쓰지 않은 글은 지시로 받아들이지 않습니다.
- 브라우저와 컴퓨터 사용은 기본적으로 OMP 승인 설정을 따르므로 묻지 않고 실행할 수 있습니다.
  `eval`을 실행할 때마다 승인을 받으려면 대화는 `[cataly]`, 작업 세션은 `[work]`에
  `eval = "ask"`를 설정하세요. [설정 문서](docs/config.md)를 참고하세요.
- 설치만으로는 아무것도 실행하거나 설정하지 않습니다. `cataly setup`은 요약을 보여주고, 사용자가
  승인하기 전에는 아무것도 바꾸지 않습니다.
- 음성 통화에는 본인의 OpenAI·Gemini 키나 음성 사용 권한이 있는 Codex 구독을 씁니다.
  [음성 설정](docs/config.md#voice)을 적용하기 전에 하루 한도를 보여줍니다.

## Cataly가 하지 않는 것

- 스스로 일을 찾지 않습니다. 시킨 일만 합니다.
- 할 일을 찾으려고 매시간 모델을 깨우는 루프가 없습니다.
- 머지 게이트가 없습니다. 머지는 사용자가 말할 때 합니다.
- 옆에 늘 떠 있는 보조 세션이 없습니다.
- 터미널 멀티플렉서가 필요 없습니다.

## 시작하기

<table width="100%"><tr><td>

**Cataly 0.2.0은 새 제품입니다**

이 저장소의 v0.2.0 이전 릴리스와 npm `cataly` 0.2.0 이전 버전은 예전의 다른
제품입니다. 거기서 업데이트해도 설정이나 데이터는 옮겨오지 않습니다. npm 패키지를
업데이트하면 예전 명령은 사라지고 `cataly`로 바뀝니다. `cataly setup`으로 새로 시작하세요.

</td></tr></table>

### 요구 사항

- Linux 또는 macOS(x64·arm64), 또는 64비트 Windows 11(x64). Windows에서는 WSL 없이
  `cataly.exe`와 공식 `omp.exe`를 실행합니다.
- [OMP](https://omp.sh) 19.1.1 이상
- Discord 봇(설정 과정에서 만드는 법을 안내합니다), 또는 Telegram이나 Slack 봇
- npm, Bun으로 설치할 때: `PATH`에 Node.js 18 이상

### 설치

하나를 고르세요.

```sh
curl -fsSL https://raw.githubusercontent.com/vntrevx/Cataly/main/install.sh | sh
```

```sh
npm install --global cataly
```

```sh
bun add --global cataly
```

`install.sh`는 최신 정식 릴리스를 받아 해시와 서명을 확인한 뒤 `~/.local/bin`에
`cataly`를 설치합니다. npm과 Bun은 `cataly` 패키지로 같은 실행 파일을 설치합니다.

**macOS:** [로그인 서비스](docs/config.md#cataly-service-enable)를 쓰려면 Bun이 `PATH`에
있어야 합니다. 서비스가 띄운 헤드리스 세션에 손쉬운 사용이나 화면 기록이 필요하면
macOS는 Bun의 권한을 확인합니다. 서비스 없이 터미널에서 `cataly hub`를 실행해도 됩니다.

**Windows:** [Cataly 설치 파일 다운로드](https://github.com/vntrevx/Cataly/releases/latest/download/cataly-windows-x64-setup.exe)를
누른 뒤, 받은 파일을 더블클릭하고 **설치**를 누르세요.
현재 Windows 계정에 설치하고 사용자 `Path`에 `cataly`를 등록합니다.
WSL, 관리자 권한, npm, PowerShell 명령 입력은 필요 없습니다.

자동화할 때는 `npm install --global cataly` 또는 릴리스의 `install.ps1`을 사용하세요.

```powershell
.\install.ps1
```

Windows용 설치 프로그램은 릴리스 서명을 검증한 뒤 `%LOCALAPPDATA%\Cataly`에 설치합니다.
세션을 실행하려면 [Windows용 OMP](https://omp.sh/)를 별도로 설치하세요.
새 로컬 세션은 기본적으로 터미널 없이 실행합니다. Tern에서 보려면 Tern을 열고
`[sessions]`에 `runtime = "tern"`을 설정하세요. 허브의 `Path`에 `tern.exe`가 없다면
같은 섹션의 `tern`에 실행 파일의 절대 경로를 지정하세요.
Windows SSH 워커는 일반 체크아웃과 격리된 빈 작업공간을 모두 지원합니다.

**Connect Discord**에서 음성 통화도 설정할 수 있습니다. 기본값은 현재 설정 유지이며,
**Off**로 끌 수 있습니다. 채널과 하루 통화 시간(분)을 지정하세요.
OpenAI와 Gemini는 API 키로 과금됩니다. 가려진 입력란에 키를 넣고 하루 비용 한도(미국 달러)를
확인하세요. **Codex**는 음성을 지원하는 구독과 `codex login`이 필요하며 API 키를 쓰지 않습니다.
**Apply** 전에 제공자와 한도를 확인하세요. 글로만 대화할 때는 음성 키가 필요 없습니다.

### 처음 설정

```sh
cataly setup
```

봇 토큰을 묻고 초대 링크를 보여준 다음 나머지를 준비합니다. 홈 방 `#cataly`,
상태 방 `#cataly-ops`, 모델, 승인 버튼, 기본 작업을 준비합니다.
자동 실행에는 Linux에서 systemd, macOS에서 launchd를 사용합니다. Windows에서는
로그인 시 자동 실행을 선택하면 허브가 비정상 종료됐을 때 자동으로 다시 시작합니다.
직접 시작하려면
터미널에서 `cataly hub`를 실행하세요. 끝나면 `#cataly`에 글을 쓰세요.

터미널에서 처음 Discord를 설정할 때 소유자만 읽을 수 있는 OpenAI 키 파일(`secrets/voice-key`)이 있으면 음성 통화도 켭니다.
통화 요금은 이 키로 청구되며 기본 한도는 하루 30분, 3달러입니다. 키가 없어도 글로 대화할 수 있습니다.
통화를 쓰지 않으려면 `--voice off`, 나중에 켜려면 `cataly setup --voice on`을 쓰세요.
`--voice-provider gemini`를 더하면 Gemini 키로 Google의 Gemini Live를 통해 대화합니다.

## 평소 사용

| 명령 | 하는 일 |
| --- | --- |
| `cataly status [영역]` | 허브 상태를 봅니다. `chat`, `work`, 메신저 이름, `voice`, `jobs`, `workers`, `stats`로 자세히 봅니다. |
| `cataly health` | 아직 고칠 것과 고치는 방법을 알려줍니다. |
| `cataly update` | 허브를 순서대로 멈추고(작업 중인 세션은 끊지 않습니다) 새 버전을 설치한 뒤 다시 띄워 돌던 세션을 이어갑니다(일시 정지한 세션은 그대로 둡니다). 새 버전이 응답하지 않으면 되돌립니다. |
| `cataly rollback` | 이전 버전으로 돌아갑니다(`install.sh` 설치). |
| `cataly service disable` 후 `cataly uninstall` | 서비스와 프로그램을 지웁니다. 설정(`~/.config/cataly`)과 상태(`~/.local/state/cataly`)는 남깁니다. |

새 릴리스가 나오면 허브가 홈 방에 한 번 알려줍니다. npm이나 Bun으로 설치했다면
설치한 패키지 관리자로 업데이트합니다.

0.2.11로 업데이트하나요? [이전 이름은 이번 버전에서 경고와 함께 계속 쓸 수 있습니다](docs/config.md#names-in-0211).

<table width="100%"><tr><td>

**초기 버전**

가장 많이 쓰인 환경은 Linux x86_64이고, macOS와 arm64도 같은 테스트를 통과합니다. Discord(음성 포함)로는 매일 쓰고 있고,
Telegram과 Slack은 테스트는 통과했지만 실제 사용은 아직 적습니다.

</td></tr></table>

## 여러 대의 PC

허브 하나, 봇 하나로 다른 컴퓨터를 SSH(원하면 Tailscale 위)로 워커로 쓸 수 있습니다. 허브에서
`cataly worker add user@host`를 실행하면 다른 컴퓨터에서 실행할 `cataly worker init` 줄을 보여 줍니다. 그
줄은 허브의 키를 Cataly 워커 모드에만 허용하고 그 컴퓨터의 호스트 키 지문을 보여 줍니다. 그다음
`cataly worker add user@host --host-key SHA256:…`로 고정하고 연결을 확인합니다. 상태는
`cataly status workers`와 `cataly worker doctor`로 봅니다. 그곳의 작업 세션은 그 사용자의 권한으로
도구를 실행하므로 전용 OS 사용자를 권합니다. "linux-box에서" 해 달라고 하거나 그 컴퓨터에만 있는
플랫폼을 말하면 Cataly가 그곳에서 일을 시작합니다. 워커는 푸시된 커밋에서 자기 저장소 클론을 쓰므로 허브의 커밋 안 된 수정은 따라가지 않고,
스레드 첫 줄이 그렇게 알려 줍니다. 워커가 꺼져 있으면 일은 기다렸다가 연결되면 시작하고, 연결이 끊기면
워커가 돌아올 때 같은 세션에서 이어 갑니다.

디스크 사용량 확인처럼 저장소가 필요 없는 일은 워커를 지정하고 `workspace: "empty"`로 열 수 있습니다.
그 워커의 빈 폴더에서 작업하며, 닫았다가 다시 열어도 파일과 세션이 그대로 남습니다.

## 도움

문제나 아이디어는 [Issues](https://github.com/vntrevx/Cataly/issues)에 남겨주세요.
공개 글에는 토큰, ID, 개인 대화 내용을 넣지 마세요.

소스에서 빌드하거나 기여하려면 [CONTRIBUTING.md](CONTRIBUTING.md)를 보세요.

## 라이선스

Cataly는 [MIT 라이선스](LICENSE) 오픈소스이며, 소스는 이 저장소에 있습니다. 0.2.10까지의 릴리스는
GNU AGPL 3.0으로 배포됐습니다.
Cataly는 별도로 설치하는 [oh-my-pi (OMP)](https://github.com/can1357/oh-my-pi) 위에서
돌아갑니다. 서드파티 라이선스는 모든 릴리스의 `THIRD-PARTY-NOTICES-<target>.txt`에 들어 있습니다.

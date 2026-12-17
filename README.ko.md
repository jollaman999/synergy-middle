[English](README.md)

# synergy-middle

![GNOME 이 클립보드 공유를 한 번 묻고, adaptive 모드의 트레이 메뉴와 설정 창에서 레이트가 클라이언트를 따라 오르내리고, 서버에서 복사한 글이 여기에 붙고, 서식 있는 글(굵게, 색, 표)과 그림이 LibreOffice Writer 에 붙고, 끝으로 고정 모드가 한 레이트를 지킵니다](docs/demo.ko.gif)

고사양·고폴링레이트 마우스를 Synergy 에서도 그대로 쓰세요.

Synergy 클라이언트 옆에서 도는 작은 중계 프로그램입니다. 절대 좌표 커서 이동
(`DMMV`)만 간격마다 가장 최신 것 하나로 줄여서 넘기고, 나머지 메시지는 그대로
통과시킵니다.

## 왜 필요한가

게이밍 마우스는 위치를 1초에 1000-8000번 보고합니다. 마우스를 꽂은 PC 에서는
그만큼 입력 지연이 줄어듭니다. 하지만 Synergy 를 거치면 보고 하나하나가 커서
이동 메시지가 되어 서버가 다른 PC 로 초당 수천 개를 보내고, 클라이언트는 그걸
전부 적용해야 합니다.

Windows 서버와 GNOME Wayland 클라이언트에서 잰 결과입니다.

| 마우스 폴링 레이트 | 클라이언트가 받은 이동 | 클라이언트 커서 |
|---|---|---|
| 1000 Hz | 초당 약 1,900개 | 눈에 띄게 끊기며 움직임 |
| 8000 Hz | 초당 약 3,500개 | 눈에 띄게 끊기며 움직임 |
| 250 Hz | 초당 약 500개 (1000 Hz 비율로 추정) | 부드러움 |

폴링 레이트를 낮추면 클라이언트는 나아지지만, 서버 PC 화면에서도 비싼 마우스로
얻은 낮은 지연을 포기하게 됩니다. synergy-middle 은 마우스를 최대 폴링 레이트로
둔 채 클라이언트로 들어가는 길에서만 이동을 줄입니다. 클라이언트 화면은 1초에
60-144번 다시 그려지므로, 초당 수백 번의 갱신이면 화면에 보일 수 있는 만큼은
다 보입니다.

Windows 서버 참고: "포인터 정확도 향상" 이 켜져 있으면, 저희 환경에서는
폴링 레이트가 높을수록 커서가 덜 움직였습니다. Windows 가속이 보고 한 번에 담긴
이동량으로 속도를 판단하는 것으로 보입니다. 끄고 나니 폴링 레이트와 상관없이
포인터 속도가 같아졌습니다.

## 동작 방식

- 서버 → 클라이언트: 메시지를 Synergy 프레임(4바이트 빅엔디언 길이 + 내용)
  단위로 읽습니다. 커서가 움직이는 동안에는 `1 / polling_rate` 마다 한 번씩
  정해진 박자로, 지난 박자 이후 들어온 이동 중 가장 최신 것 하나만 보냅니다.
  잠잠하던 뒤 처음 들어온 이동은 바로 보내고 그 시각부터 새 박자를 시작합니다.
  Linux 에서는 같은 PC 의 클라이언트가 이미 보낸 것을 아직 안 읽었으면 이동을
  들고 있다가, 다 읽으면 가장 최신 것 하나만 보냅니다. 다른 메시지(클릭,
  키 입력, 클립보드, 화면 진입·이탈, 연결 유지)가 오면 들고 있던 이동부터
  보내므로, 클릭은 화면에 보이던 커서 위치에서 눌립니다.
- 고르게 펴기(smoothing, 기본 켜짐): 네트워크가 이동을 잡고 있다가 여러 개를
  한꺼번에 넘기면 어떤 박자는 새 이동이 없고 다음 박자가 두 칸을 뜁니다. 이동이
  고르게 올 때는 늦추지 않고 끈 때처럼 박자마다 가장 최신 이동을 보냅니다. 몰려
  오는 것이 이어지면(한 번 읽은 이동이 한 박자 넘게 걸쳐 있는 일이 0.5초 안에 두
  번), 한 번에 읽은 이동들을 직전 읽기와 이번 읽기 사이에 고르게(이동 하나당 최대
  1.5ms) 펴 놓고, 박자마다 그 시간축에서 조금 앞 시점의 위치를 앞뒤 이동을 잇는
  직선 위에서 골라 보냅니다. 얼마나 앞인지는 한 번 읽은 이동이 걸친 시간만큼,
  최대 두 박자(1000Hz 에서 2ms)까지 늘어나고, 늘어나는 동안 커서는 뒤로 가지 않고
  잠시 멈춥니다. 마지막으로 몰려 온 뒤 0.5초가 지나면 다시 0 으로 줄어들고, 그동안
  커서는 움직인 속도보다 최대 1/8 빨리 따라잡습니다. 가장 최신 이동보다 앞을
  짐작하지는 않습니다. 이동이 멈추면 마지막 이동은 끈 때보다 늦어도 두 박자 안에
  나갑니다. 다른 메시지 앞에서는 지금처럼 중간 위치가 아니라 가장 최신 이동 그
  자체를 먼저 보냅니다. 화면에 들어오거나 나갈 때는 그때까지의 이동도 잊습니다.
  클라이언트가 커서를 서버가 알려 준 자리에 놓으므로, 그 뒤 첫 이동은 떠난 자리에서
  잇는 직선 위가 아니라 그 이동 그대로 바로 나갑니다.
- 클라이언트 → 서버: 클립보드(아래)를 빼고 그대로 복사합니다.
- 네트워크가 잠깐 막혔다 풀리며 몰려온 이동은 가장 최신 하나로 줄어듭니다.
  밀린 이동을 다시 재생하지 않고 커서가 있어야 할 자리로 바로 갑니다.
- 자동 조절 모드(모든 운영체제의 기본): 커서가 움직이는 동안 25ms 마다(멈춰 있으면 1초마다)
  클라이언트 입력 소켓의 데스크톱 쪽 끝에 쌓인 못 읽은 바이트(Recv-Q)를 읽습니다.
  Wayland 에서는 libei 소켓의 컴포지터 쪽,
  libei 가 없으면 클라이언트 X 연결의 X 서버 쪽입니다. 따로 설정할 것은 없습니다.
  클라이언트는 중계 포트로 들어온 TCP 연결로, 데스크톱은 `$XDG_RUNTIME_DIR/wayland-N`
  이나 `/tmp/.X11-unix/XN` 을 열고 있는 프로세스로 NETLINK_SOCK_DIAG 와 /proc 에서
  찾습니다(`ss` 없음, 추가 권한 없음). 그 뒤로는 그 소켓만 물어서 부담이 적습니다.
  Windows·macOS 와, Linux 에서 그런 소켓을 못 찾았을 때는 클라이언트의 답 시간을
  잽니다. 커서가 움직이는 동안 25ms 에 한 번까지, 한 번에 하나씩 이동 뒤에 화면 정보
  요청(`QINF`)을 끼우고 클라이언트의 답(`DINF`)은 중계기가 가져가 서버에는 가지
  않습니다. 클라이언트는 받은 순서대로 처리하므로 답이 8ms 이상 늦거나 8ms 가 지나도
  답이 없으면 앞선 이동을 아직 처리 중인 것이라 밀림으로 셉니다. 답해도 클라이언트에는
  바뀌는 것이 없고, 서버가 직접 보낸 요청의 답은 전처럼 서버로 갑니다. 쓰는 신호는
  `adaptive signal: ...` 로 로그에 남고 정보 창에 나옵니다.
  레이트는 `min_polling_rate` 와 `max_polling_rate` 사이의 아무 정수 Hz(예: 1370 Hz)가
  될 수 있어서, 단계 하나 아래가 아니라 데스크톱이 받아 내는 가장 높은 레이트에
  머뭅니다. 샘플은 커서가 움직이는 동안만 세고, 움직인 샘플이 40개(꾸준히 움직이면
  1초) 모일 때마다 판정합니다. 그래서 계속 움직이면 약 1초마다 판정하고, 멈춰 있으면
  판정하지 않습니다. 샘플은 바로 앞 샘플도 밀렸을 때만 밀린 것으로 셉니다. 커서가
  움직이는 동안에는 레이트와 상관없이 지나가던 이벤트 하나가 샘플에 걸릴 수 있지만,
  뒤처진 데스크톱은 25ms 넘게 밀린 채로 있습니다. 샘플의 10% 이상에서 밀림이 보이면
  밀린 판정입니다. 밀린 판정은
  레이트를 10-25% 내리고, 밀림이 많을수록 더 크게 내립니다. 30% 미만이면 2번 연속일
  때만 내려서 한 번 잠깐 막힌 것으로는 내리지 않습니다. 밀림이 전혀 없는 판정은 10%
  올립니다. 조금씩 바꿔서 박자가 갑자기 달라져 보이지 않게 합니다. 내린 뒤에는
  깨끗한 판정 3번이 지나야 다시 올리고, 다음 10번의 판정 동안은 밀렸던 레이트보다
  낮게 머물러 한계 근처에서 오르내리지 않습니다. 트레이에 지금 쓰는 레이트가
  나옵니다. 레이트 변경 로그는 5초에 최대 한 줄이고, 그 사이의 변경은 다음 줄에 횟수와
  오간 범위로 묶어 남깁니다. 감시 대상(클라이언트·데스크톱)이 바뀔 때도 로그를
  남깁니다.
- 중계 스레드 둘(서버 → 클라이언트: 이동·클릭·키, 클라이언트 → 서버: 연결 유지·화면
  정보·클립보드)은 CPU 가 바쁠 때도 박자가 밀리지 않게 우선순위를 올려 달라고 요청합니다. Linux 는 rtkit 으로
  SCHED_RR, 실시간이 거절되면 nice 를 낮추고, Windows 는 MMCSS "Games" 작업에
  들어갑니다. macOS 는 Mach time constraint 정책(오디오 스레드가 쓰는 실시간 등급)을,
  거절되면 user-interactive QoS 등급을 씁니다. 결과는 `thread priority: ...` 로그로 남깁니다. Linux 에서 이 요청은
  뒤에서 따로 보내므로 시스템 버스가 응답하지 않아도 중계가 기다리지 않습니다. 중계
  스레드는 rtkit 요청을 20초에 10번까지만 쓰고, rtkit 이 바쁘다고 하면 같은
  스레드를 21초 뒤에 다시 요청합니다. 실시간 스레드가 오래 쉬지 못하면(바이트가 쉬지
  않고 몰려올 때) 20ms 마다 잠깐 잠들고, 그래도 RLIMIT_RTTIME 에 닿으면 프로세스가
  죽는 대신 보통 스케줄링으로 내려가고 그 사실을 로그로 남깁니다.
- 중계기에 붙은 Synergy 클라이언트도 이동을 입력 이벤트로 바꾸는 일을 순서를
  기다리지 않고 하도록 우선순위를 올립니다. Linux 는 클라이언트의 모든 스레드를
  rtkit 이 허용하는 가장 낮은 nice 값(MinNiceLevel, 실시간 아님)으로 올리고,
  연결될 때 한 번, 그 뒤 5초마다 새로 생긴 스레드에도 적용합니다. 스레드마다 한
  번만 요청하고, rtkit 의 사용자별 상한(20초에 약 25번)을 사운드 서버 몫으로 남기게
  20초에 12번까지만 씁니다. 다른 사용자의 클라이언트나 다른 컴퓨터의 클라이언트는
  건드리지 않습니다. Windows 는 중계기와 클라이언트 프로세스를 "높음" 우선순위
  클래스로 올립니다. macOS 는 클라이언트를 건드리지 않습니다. 결과는
  `client priority: ...` (Windows 는 `process priority: ...` 도) 로그로 남깁니다.
- 1분마다 받은 이동 수, 보낸 이동 수, 현재 레이트를 로그로 남깁니다.

TLS 없는 TCP 만 지원합니다. Synergy 에서 TLS 를 켜면 중계 프로그램이 내용을
읽을 수 없습니다.

## 설치

synergy-middle 은 하나만 돕니다. 도는 중에 다시 띄우면(로그인 자동 시작과 손으로 띄운
것이 겹칠 때 등) 새로 띄운 쪽이 `synergy-middle is already running` 을 로그에 남기고
0 으로 끝납니다. 설정 창, 정보 창, 설치 창도 하나씩만 열립니다. 이미 떠 있는 창을
(트레이 메뉴 등에서) 다시 열면 떠 있는 창이 앞으로 옵니다. 트레이 아이콘을 누르면 설정
창이 열립니다. GNOME 에서는 한 번 누르면 메뉴가 나오므로 두 번 누릅니다. 다른 곳에서는
메뉴가 오른쪽 버튼에 있습니다. macOS 에서는 다른 메뉴 막대 아이콘처럼 누르면 메뉴가
나옵니다. 메뉴의 "정보..." 는 버전·빌드 커밋과 중계기가 지금 하는
일(상태, 폴링 레이트, 붙은 클라이언트, 스레드 우선순위, 실행 시간)을 보여 주는 창을
엽니다(명령줄에서는 `synergy-middle --info`).

### Linux

[Releases](https://github.com/jollaman999/synergy-middle/releases) 에서 CPU 에 맞는
압축 파일을 내려받습니다(`uname -m` 이 CPU 를 알려 줍니다).

| CPU | 압축 파일 |
|-----|-----------|
| x86_64 | `synergy-middle-vX.Y.Z-x86_64-linux.tar.gz` |
| aarch64 (ARM64) | `synergy-middle-vX.Y.Z-aarch64-linux.tar.gz` |

둘 다 glibc 2.31 기준으로 빌드해서 2020년 무렵 이후의 리눅스 데스크톱(Ubuntu 20.04,
Debian 11 이후)에서 돌아갑니다. 설정 창은 열 때 시스템의 X11, Wayland, OpenGL
라이브러리를 씁니다.

```sh
tar xzf synergy-middle-v*-$(uname -m)-linux.tar.gz
cd synergy-middle-v*-$(uname -m)-linux
./install.sh
```

`install.sh` 는 바이너리를 `~/.local/bin` 에 복사하고,
`~/.config/synergy-middle/config.yaml` 이 없으면 예시로 만들고,
`~/.config/autostart/synergy-middle.desktop` 으로 로그인할 때 자동으로 띄우고,
앱 메뉴에 "synergy-middle" 항목을 넣습니다. 아이콘은
`~/.local/share/icons/hicolor/scalable/apps/synergy-middle.svg` 에 둡니다. 이 항목은
synergy-middle 을 띄우고, 이미 떠 있으면 설정 창을 엽니다. 그다음:

1. 로그아웃하지 않고 한 번 띄웁니다: `~/.local/bin/synergy-middle &`
2. 트레이 아이콘(또는 앱 메뉴)에서 설정을 열고 `upstream` 을 Synergy 서버
   주소로 바꾼 뒤 저장합니다(Save 또는 Ctrl+S, Esc 는 창 닫기). 예: `192.0.2.10:24800`.
   저장하면 바로 반영됩니다. 항목에 마우스를 올리면 자세한 설명이 나옵니다.
3. Synergy 클라이언트의 서버 주소를 `127.0.0.1`(포트 24800)로 바꿉니다.

트레이 아이콘은 StatusNotifierItem(KDE, XFCE, Cinnamon, MATE, LXQt, 그리고
AppIndicator 확장이 켜진 GNOME. Ubuntu 는 기본으로 켜져 있음)으로 띄우고, X11 에서는
XEmbed 트레이로도 띄웁니다. 확장이 없는 순정 GNOME 에는 트레이가 없으니 앱 메뉴
항목을 씁니다. 아이콘은 흰 커서이고 오른쪽 아래 점이 상태를 알려 줍니다: 연결되면
연두색, Synergy 클라이언트를 기다리는 동안 회색, 서버에 닿지 못하면 호박색,
설정 파일에 오류가 있으면 빨간색입니다.

`./install.sh --systemd` 는 트레이 없이 systemd 사용자 서비스로 돌립니다
(`systemctl --user enable --now synergy-middle`). `./install.sh --uninstall` 은
synergy-middle 을 멈추고 로그·상태(`~/.local/state/synergy-middle`, 기록한 트레이스
포함)와 함께 지웁니다. 터미널에서 돌리면 설정 파일도 지울지 묻고, 물을 터미널이
없으면 남깁니다. `./install.sh --purge` 는 묻지 않고 설정 파일까지 지웁니다. 되돌리려면 Synergy 클라이언트의 서버 주소를 원래
서버로 다시 바꾸고 트레이에서 synergy-middle 을 끕니다.

### Windows

CPU 에 맞는 압축 파일을 내려받습니다(PowerShell 에서 `$env:PROCESSOR_ARCHITECTURE` 가
`AMD64` 나 `ARM64` 를 알려 줍니다).

| CPU | 압축 파일 |
|-----|-----------|
| x86_64 (AMD64) | `synergy-middle-vX.Y.Z-x86_64-windows.zip` |
| aarch64 (ARM64) | `synergy-middle-vX.Y.Z-aarch64-windows.zip` |

풀고 PowerShell 에서 `install.ps1` 을 실행합니다(`powershell -ExecutionPolicy Bypass -File install.ps1`).
프로그램을 `%LOCALAPPDATA%\Programs\synergy-middle` 에 복사하고,
`%APPDATA%\synergy-middle\config.yaml` 을 예시에서 `clipboard: false` 로 바꿔 만들고, 로그인할 때 자동으로
띄우고, 시작 메뉴에 "synergy-middle" 을 `synergy-middle.ico` 아이콘으로
넣습니다. 이 항목은 프로그램을 띄우고, 이미 떠 있으면 설정 창을 엽니다. `install.ps1 -Uninstall` 은 실행 중인 것을 멈추고 로그·상태
(`%LOCALAPPDATA%\synergy-middle`)와 함께 지우며, 설정 파일도 지울지 묻습니다.
`install.ps1 -Purge` 는 묻지 않고 설정 파일까지 지웁니다. 여기서도 자동 조절 모드가 기본입니다. 읽을 컴포지터 대기열이 없으므로
클라이언트의 답 시간을 잽니다(동작 방식 참고). 예전 install.ps1 이 만든 설정은
`mode: fixed` 라서 바꾸기 전까지 fixed 로 돕니다.

### macOS

실제 Mac 에서는 아직 돌려 보지 않았습니다. macOS 빌드는 GitHub 의 macOS 러너에서만
빌드·시험·실행해 봤습니다(`.github/workflows/macos.yml`).

`synergy-middle-vX.Y.Z-aarch64-macos.tar.gz`(Apple silicon) 또는
`synergy-middle-vX.Y.Z-x86_64-macos.tar.gz`(Intel) 를 내려받고 터미널에서:

```sh
tar xzf synergy-middle-v*-macos.tar.gz
cd synergy-middle-v*-macos
sh install-mac.sh
```

`install-mac.sh` 는 `synergy-middle.app` 을 `~/Applications` 에 복사하고,
`~/Library/Application Support/synergy-middle/config.yaml` 이 없으면 예시에서 `clipboard: false` 로 바꿔 만들고,
`~/Library/LaunchAgents/io.github.jollaman999.synergy-middle.plist` 로 로그인할 때
띄우게 한 뒤 바로 띄웁니다. 메뉴 막대에 포인터 아이콘이 나옵니다. 그 아이콘의 설정에서
`upstream` 을 Synergy 서버로 정하고, Synergy 클라이언트의 서버 주소를 `127.0.0.1`
(포트 24800)로 바꿉니다. `sh install-mac.sh --uninstall` 은 실행 중인 것을 멈추고
로그(`~/Library/Logs/synergy-middle`)·상태와 함께 지우며, 설정 파일도 지울지 묻습니다.
`sh install-mac.sh --purge` 는 묻지 않고 설정 파일까지 지웁니다.

앱은 등록된 개발자 서명이 없습니다. `install-mac.sh` 가 설치한 사본의 격리(quarantine)
표시를 지우므로 macOS 가 묻지 않고 엽니다. 압축을 푼 앱을 직접 열려면 오른쪽 버튼으로
눌러 "열기" 를 고르거나, 먼저 `xattr -dr com.apple.quarantine synergy-middle.app` 을
실행합니다.

macOS 에서는:

- 다른 운영체제처럼 자동 조절 모드가 기본이고, 클라이언트의 답 시간을 잽니다(동작
  방식 참고).
- `clipboard` 는 `false` 만 됩니다. macOS 용 Synergy 클라이언트가 클립보드를 직접
  공유합니다.
- 중계 스레드는 Mach time constraint 정책을 받고(동작 방식 참고), Synergy
  클라이언트의 우선순위는 건드리지 않습니다.

### 트레이에서 설치·삭제

프로그램이 설치 스크립트와 같은 자리에 스스로 설치할 수도 있어서, 실행 파일(macOS 는
`synergy-middle.app`) 하나만 있으면 됩니다. 띄운 뒤 트레이 메뉴에서 "설치..." 를
고르면 무엇을 어디에 두는지(프로그램, 로그인 시 실행, 메뉴 항목, 아이콘, 없을 때만
만드는 설정 파일) 보여 주는 창이 열리고, "설치" 를 누르면 그 자리에 둡니다. 창을 닫으면
중계기가 설치된 사본으로 다시 시작합니다. 설치된 뒤에는 메뉴에 "제거..." 가 대신
나옵니다. 그 창은 다른 synergy-middle 프로세스를 멈추고, 설치된 것과 로그·상태를
지우고, "설정 파일도 지우기" 를 고르지 않으면 설정 파일은 남깁니다. 창을 닫으면
synergy-middle 이 끝납니다. Windows 에서는 실행 중인 프로그램을 지울 수 없어
`%TEMP%`(다른 드라이브에 있으면 프로그램 옆)로 옮깁니다. 관리자 권한으로 제거했으면
다음 재시작 때 Windows 가 지우고, 아니면 창이 옮긴 곳을 알려 주며 다음 설치나 제거가
지웁니다.
`install.sh --systemd` 로 만든 systemd 사용자 서비스는 끄고 유닛 파일을 지웁니다.
돌고 있는 서비스는 제거가 먼저 멈추고, 설치는 그대로 둡니다. 쓸 수
없는 폴더가 있으면 창이 그렇다고 알리고 "관리자 권한으로 실행" 을 내놓습니다(Linux 는
pkexec, Windows 와 macOS 는 시스템의 관리자 확인 창). XEmbed 트레이에는 메뉴가 없으니
거기서는 `synergy-middle --setup` 으로 창을 엽니다. 명령줄에서는
`synergy-middle --install`, `synergy-middle --uninstall`,
`synergy-middle --uninstall --purge`(설정 파일까지) 가 같은 일을 하고 단계마다 한 줄씩
찍습니다.

### 소스에서 빌드

```sh
cargo test
cargo build --release
./install.sh
```

`Makefile` 이 같은 단계를 묶어 둡니다. `make` 만 치면 대상 목록이 나옵니다.

```sh
make test
make install        # cargo build --release 뒤 ./install.sh
make release        # dist/ 에 x86_64·aarch64 압축 파일과 SHA256SUMS
```

Mac 에서는 `cargo build --release` 로 프로그램을 빌드합니다. 앱 묶음과 압축 파일은
`v*` 태그나 손으로 돌리는 `.github/workflows/macos.yml` 이 만들어 artifact 로
남깁니다.

`make release` 는 `scripts/build-release.sh` 를 돌리고, 이 스크립트는 docker 로
`Dockerfile`(BuildKit)에서 Linux 와 Windows 바이너리를 x86_64 와 aarch64 로 빌드합니다.
`./scripts/build-release.sh linux-aarch64`(또는 `make release TARGETS=linux-aarch64`)는
압축 파일 하나만 만들고, `linux`, `windows`, `x86_64`, `aarch64` 는 그에 맞는 둘을
만듭니다. aarch64 Linux 는 Debian 의 gcc-aarch64-linux-gnu 로, aarch64 Windows 는
버전과 체크섬을 고정한 [llvm-mingw](https://github.com/mstorsjo/llvm-mingw) 로 크로스
빌드합니다. 바이너리만 꺼내려면:

```sh
docker build --target linux-x86_64 -o dist/out .      # dist/out/synergy-middle
docker build --target linux-aarch64 -o dist/out .     # dist/out/synergy-middle
docker build --target windows-x86_64 -o dist/out .    # dist/out/synergy-middle.exe
docker build --target windows-aarch64 -o dist/out .   # dist/out/synergy-middle.exe
```

맨 위의 데모는 `make demo-gif` 로 찍습니다. 중계기를 빌드한 뒤 `scripts/demo-gif/` 로
버리는 Ubuntu 26.04 GNOME 컨테이너(밝은 Yaru 테마, Ubuntu Dock, 윗줄 트레이, 클립보드용
데스크톱 포털, 글·HTML·그림을 붙여 넣을 텍스트 편집기와 LibreOffice Writer)에서 영어판
`docs/demo.gif` 와 데스크톱·자막이 한국어인 `docs/demo.ko.gif` 를 녹화하므로, 다시 찍어도
같은 데스크톱이 나옵니다. `make demo-gif DEMO_LANGS=ko` 는 한국어판만 찍습니다.

`linux` 와 `windows` 도 x86_64 단계의 이름으로 그대로 됩니다.
`make docker-linux-aarch64` 같은 `Makefile` 의 `docker-*` 대상도 같은 명령을 돌립니다.

## 설정

`~/.config/synergy-middle/config.yaml` (또는 `$XDG_CONFIG_HOME/synergy-middle/config.yaml`,
Windows 는 `%APPDATA%\synergy-middle\config.yaml`, macOS 는
`~/Library/Application Support/synergy-middle/config.yaml`):

```yaml
upstream: 192.0.2.10:24800     # 필수: Synergy 서버, HOST:PORT
listen: 127.0.0.1:24800        # 로컬 Synergy 클라이언트가 붙을 주소, IP:PORT
mode: adaptive                 # adaptive | fixed
polling_rate: 1000             # 클라이언트로 넘기는 커서 이동의 초당 최대 횟수,
                               # 자동 조절 모드에서는 시작값
min_polling_rate: 250          # 자동 조절 범위 (adaptive 에서만)
max_polling_rate: 8000
smoothing: true                # true | false, 몰려 올 때 이동을 고르게 펴기
clipboard: true                # true | false, 클립보드 공유 (Linux 만)
language: auto                 # auto | en | ko | ja | zh-CN | zh-TW | de | fr | es
update: notify                 # notify | off, 하루에 한 번 새 릴리스 확인
```

레이트는 Hz 단위이고 125, 250, 500, 1000, 2000, 4000, 8000 중 하나여야 합니다.
마우스 폴링 레이트처럼 `polling_rate: 1000` 이면 1초에 커서 이동을 최대 1000번
넘기고, 그 사이에 들어온 이동은 가장 최신 것 하나만 보냅니다. adaptive 에서는
`min_polling_rate <= polling_rate <= max_polling_rate` 여야 하고, 실제 레이트는 그
범위 안의 아무 정수 Hz 로 움직입니다. fixed 에서는 범위 키를 쓰면 에러입니다.

`smoothing: true`(기본)는 네트워크에서 몰려 온 이동을 제 박자들에 고르게 펴서
커서가 일정한 속도로 움직이게 합니다. 몰려 오는 동안에만 최대 두 박자(1000Hz 에서
2ms) 늦추고, 고르게 올 때는 늦추지 않습니다. `smoothing: false` 면 박자마다 가장
최신 이동 하나만 보냅니다. 값은 `true` 와 `false` 만 받습니다.

`clipboard: true`(Linux 기본)는 클립보드를 공유합니다. 아래 클립보드 절을
보세요. Windows 와 macOS 에서는 Synergy 클라이언트가 클립보드를 직접 공유하므로 이
키는 `false` 만 받고 기본값도 `false` 입니다.

`language: auto`(기본)는 트레이와 설정 창을 시스템 언어로 보여 줍니다. 아래 언어
절을 보세요.

`update: notify`(기본)는 중계 시작 1분 뒤와 그 뒤 하루에 한 번 새 릴리스를 확인해
알려 주고, `update: off` 는 정보 창에서 요청할 때만 확인합니다. 아래 업데이트 절을
보세요.

`upstream` 말고는 모두 생략할 수 있습니다. 바꾼 설정은 파일을 저장하면 바로
반영됩니다. 모르는 키나 허용 목록 밖의 값이 있으면 그 이름을 알려주고 시작하지
않습니다. 실행 중에 잘못된 값을 저장하면 파일을 고칠 때까지 이전 설정으로 계속 돕니다.

실행 인자가 설정 파일보다 우선합니다.

```
--config FILE              읽을 YAML 설정 파일
--listen IP:PORT           로컬 Synergy 클라이언트가 붙을 주소 (기본 127.0.0.1:24800)
--upstream HOST:PORT       실제 Synergy 서버 (여기나 설정 파일 중 한 곳에 필수)
--mode adaptive|fixed      데스크톱 밀림에 맞춰 레이트 조절, 또는 고정 (기본 adaptive)
--polling-rate HZ          클라이언트로 넘기는 커서 이동의 초당 최대 횟수,
                           자동 조절에서는 시작값 (기본 1000)
--min-polling-rate HZ      자동 조절 최저 레이트 (기본 250)
--max-polling-rate HZ      자동 조절 최고 레이트 (기본 8000)
--smoothing true|false     몰려 올 때 이동을 고르게 펴기, 최대 두 박자 늦어짐 (기본 true)
--clipboard true|false     데스크톱 포털로 클립보드 공유 (기본 true, Windows·macOS 는 false 만)
--trace FILE               시각 기록을 FILE 에 남김 (아래 측정 기록 참고)
--language LANG            트레이와 설정 창의 언어 (기본 auto)
--update notify|off        새 릴리스를 스스로 확인, 또는 요청할 때만 (기본 notify)
--version                  버전 출력
```

## 클립보드

GNOME Wayland 에서는 창이 없는 프로그램이 클립보드에 접근할 수 없고, 거기서 도는
Synergy 클라이언트도 마찬가지라 서버와 이 PC 사이의 복사·붙여넣기가 그냥은 안
됩니다. `clipboard: true`(Linux 기본)면 중계기가 원격 데스크톱 도구처럼 데스크톱
포털(RemoteDesktop 세션의 Clipboard)로 이 일을 합니다.

- 텍스트, HTML, 이미지를 양방향으로 주고받습니다. 이미지는 Synergy PC 사이에서는
  BMP 로 오가고 이 데스크톱에는 PNG 로 내놓습니다.
- Ctrl+V 로 붙이는 클립보드만 됩니다. 가운데 버튼으로 붙이는 기본 선택(PRIMARY)은
  포털이 다루지 않습니다.
- 크기 상한은 서버 설정을 따릅니다(Synergy 기본 3MB, 64MB 를 넘는 설정은 64MB 로
  봅니다). 넘는 것은 보내지 않고 로그에 남깁니다.
- 중계기를 처음 시작할 때 GNOME 이 클립보드 공유 허용을 한 번 묻습니다(원격
  데스크톱 허용 창, 한 번 허용. '원격 조종 허용'을 켜야 '공유'를 누를 수 있습니다). 허용은
  `~/.local/state/synergy-middle/portal-token` 에 남아 다음부터는 묻지 않습니다.
  GNOME 상단바에서 세션을 끊으면 그 뜻대로 꺼진 채로 두고, 트레이 메뉴의
  "Reconnect clipboard" 를 누를 때만 다시 엽니다.
- 파일은 안 됩니다. Synergy 서버는 파일을 클립보드로 보내지 않고, 파일 전송은
  양쪽에 Synergy 자체 기능이 있어야 합니다.

데스크톱 클립보드가 준비되면 중계기가 양방향 클립보드를 맡습니다. 서버의
클립보드는 Synergy 클라이언트 대신 데스크톱으로 가고, 이런 데스크톱에서 빈
내용이나 옛 내용밖에 못 싣는 클라이언트 자신의 클립보드 메시지는 버립니다.
여기서 복사하면 Synergy 클라이언트처럼 바로 서버에 알리고 커서가 이 화면을 떠날 때
내용을 보냅니다. 서버가 보낸 내용을 다른 프로그램(원격 데스크톱 도구 등)이 이
데스크톱에서 다시 복사해도 서버로 되돌려 보내지 않습니다. 트레이 툴팁에
`Clipboard: ready`, `waiting for permission`, `off`, 이유가 붙은 `stopped: ...`
처럼 상태가 나옵니다. `clipboard: false` 이거나 데스크톱 클립보드가 준비되지
않은 동안에는 지금처럼 모든 바이트를 그대로 넘깁니다.

## 업데이트

`update: notify` 면 중계가 시작 1분 뒤와 그 뒤 하루에 한 번 GitHub 에 이 프로젝트의
최신 릴리스를 묻습니다(`api.github.com/repos/jollaman999/synergy-middle/releases/latest`,
계정·토큰 없음). 더 새 릴리스가 있으면 트레이 메뉴에 "vX.Y.Z(으)로 업데이트" 항목이,
트레이 툴팁과 정보 창에 한 줄이 생깁니다. 정보 창의 "업데이트 확인" 버튼은
`update: off` 일 때도, 트레이가 없을 때도 씁니다. "vX.Y.Z(으)로 업데이트" 나
"vX.Y.Z 설치" 를 고르기 전에는 아무것도 내려받지 않습니다. 확인에 실패하면 로그에
한 줄 남기고, 같은 실패는 하루에 한 번만 남깁니다.

설치는 이 시스템용 릴리스 묶음(`synergy-middle-vX.Y.Z-ARCH-OS.tar.gz`, Windows 는
`.zip`)과 릴리스의 `SHA256SUMS` 를 상태 폴더의 `update/` 에 내려받고, 묶음의
SHA-256 이 `SHA256SUMS` 의 줄과 다르면 멈추며, 묶음에서 프로그램만 꺼냅니다(macOS 에서
`synergy-middle.app` 으로 실행 중이면 앱 번들 전체를 꺼내 `Info.plist` 와 서명도 새
프로그램과 맞춥니다). 그다음 실행 중인 프로그램 자리에 넣습니다. Linux 는 옆에 새
파일을 쓴 뒤 이름을 바꿔 덮고, macOS 는 옛 번들 옆에 새 번들을 풀어 이름을 바꿔 덮고,
Windows 는 실행 중인 파일을 `synergy-middle.old.exe` 로 옮겨 두고(다음
시작 때 지움) 그 자리에 넣습니다. 중계는 종료 메뉴와 같은 길로 끝나고(트레이와
클립보드 세션을 닫고, 트레이에서 연 설정 창·정보 창도 닫음) 새 버전이 같은 옵션으로
시작합니다. Linux 와 macOS 는 같은 프로세스에서 이어지므로 systemd 서비스나 로그인
세션이 그대로 따라갑니다. 사용자가 쓸 수 없는 폴더(예: `/usr/bin`)에 있는 프로그램은
건드리지 않고 툴팁에 이유를 보여 주니, 설치한 방법대로 업데이트하세요. SHA-256 은
깨진 내려받기를 막을 뿐이고 서명 확인은 없으므로, 업데이트는 이 프로젝트의 GitHub
릴리스만큼만 믿을 수 있습니다. 바뀌는 것은 프로그램뿐이고 설정 파일, 데스크톱 항목,
서비스 파일은 그대로입니다. macOS 에서는 `synergy-middle.app/Contents/MacOS/synergy-middle`
만 바뀌고 앱의 `Info.plist` 는 옛 버전 그대로입니다.

`SYNERGY_MIDDLE_UPDATE_URL` 은 GitHub 주소를 바꿉니다. 시험과 디버깅 전용이고, 이
값이 있으면 `http://` 도 받습니다.

## 언어

트레이 메뉴와 툴팁, 설정 창, 정보 창은 시스템 언어로 나옵니다. Linux 에서는 `LC_ALL`,
`LC_MESSAGES`, `LANG` 순으로 보고 `C`·`POSIX` 가 아닌 값이 처음 잡힌 것을, Windows
에서는 표시 언어를, macOS 에서는 같은 변수가 있으면(터미널이 정합니다) 그것을, 없으면
시스템 설정의 첫 번째 선호 언어를 따릅니다. 영어, 한국어, 일본어, 중국어 간체·번체, 독일어,
프랑스어, 스페인어를 지원하고 그 밖의 언어는 영어로 나옵니다. 중국어는 대만·홍콩·마카오면
번체, 나머지는 간체입니다.

설정 창 맨 위 일반 묶음의 `language` 목록, 설정 파일의 `language: ko`,
`--language ko` 중 하나로 시스템과 상관없이 언어를 고를 수 있습니다. `auto`(기본, 목록의 "시스템 언어")는
시스템을 따릅니다. 값은 `auto`, `en`, `ko`, `ja`, `zh-CN`, `zh-TW`, `de`, `fr`,
`es` 이고 그 밖의 값은 이 목록을 알려 주는 에러입니다. 창에서 고른 언어는 다른 편집이
없으면 바로 저장되고(있으면 저장 버튼으로), 창과 트레이가 바로 바뀝니다. 로그와 설정
파일, 그 키 이름과 설정 파일에서 나오는 오류 문장은 영어 그대로입니다.

한국어·일본어·중국어는 설정 창이 글꼴을 따로 들고 있지 않아 시스템에 깔린 글꼴을
씁니다. fontconfig 가 그 언어에 고르는 글꼴, 없으면 배포판이 두는 자리의 Noto Sans
CJK, 나눔고딕, IPA 고딕, WenQuanYi, AR PL UMing, Droid Sans Fallback 을 찾고,
Windows 에서는 맑은 고딕, Yu Gothic, Microsoft YaHei, Microsoft JhengHei 를, macOS
에서는 Apple SD Gothic Neo, Hiragino, Heiti, Arial Unicode 를 씁니다.
하나도 없으면 설정 창은 영어로 나오고 로그에 그렇게 남습니다. Debian·Ubuntu 에서는
`sudo apt install fonts-noto-cjk` 로 깔 수 있습니다. 트레이는 데스크톱이 그리므로
따로 글꼴이 필요 없습니다.

## 로그

설정 창 아래쪽에 Synergy 창처럼 로그의 마지막 500줄이 나옵니다. 맨 아래에 있으면
새 줄을 따라 내려가고, 글을 골라 복사하거나 Copy 단추로 통째로 복사할 수 있습니다.
로그 파일의 줄마다 `[2026-12-15T21:40:02.123] ` 처럼 쓴 때의 현지 시각이 앞에 붙고,
stderr 와 저널에는 시각 없이 나갑니다. 창에는 파일 경로가 나오지 않습니다. 중계기가
시작할 때 설정 파일과 로그 파일 위치를 로그에 남기고(`settings from ...`,
`log file: ...`), 설정 창은 편집하는 설정 파일을 남깁니다(`settings window: ...`).

Linux 에서는 `$XDG_STATE_HOME/synergy-middle/synergy-middle.log` (`XDG_STATE_HOME` 이
없으면 `~/.local/state/...`) 에 남고, 1MB 를 넘으면 `synergy-middle.log.1` 로
옮겨집니다. stderr 로도 그대로 나가서 저널에도 남습니다. GNOME 이 자동 시작으로 띄운
것은 `synergy-middle.desktop`, systemd 서비스와 직접 띄운 것은 `synergy-middle` 이라는
이름으로 남습니다.

```sh
journalctl --user -t synergy-middle.desktop -t synergy-middle -f
```

Windows 에서는 `%LOCALAPPDATA%\synergy-middle\synergy-middle.log` 에 남고, 1MB 를
넘으면 `synergy-middle.log.1` 로 옮겨집니다. 명령 프롬프트에서 띄우면 `--help`,
`--version`, 설정 에러가 그 창에 나옵니다(창 프로그램이라 프롬프트가 먼저 돌아올 수
있습니다).

macOS 에서는 `~/Library/Logs/synergy-middle/synergy-middle.log` 에 남고(콘솔 앱 목록에
나옵니다), 1MB 를 넘으면 `synergy-middle.log.1` 로 옮겨집니다. 잠금 파일과 정보 창이
읽는 `status.json` 은 `~/Library/Application Support/synergy-middle/` 에 있습니다.
synergy-middle 이 도는 환경에 `XDG_CONFIG_HOME` 이나 `XDG_STATE_HOME` 이 있으면 설정
파일, 또는 로그와 나머지 파일이 Linux 처럼 그 아래로 갑니다. launchd 가 띄운 로그인
항목에는 둘 다 없습니다.

## 측정 기록

커서가 고르지 않게 느껴질 때 측정 기록으로 원인을 가를 수 있습니다. 서버에서
이동이 몰려 도착하는지, 데스크톱이 밀리는지, 중계의 박자가 어긋나는지를 봅니다.
트레이 메뉴의 "Record trace" 를 누르면 시작하고 다시 누르면 멈춥니다(XEmbed
트레이에서는 아이콘을 가운데 버튼으로 누릅니다). `--trace FILE` 로
시작해도 됩니다. 트레이에서 켜면 파일은
`$XDG_STATE_HOME/synergy-middle/trace-<UTC 시각>.tsv` (`XDG_STATE_HOME` 이 없으면
`~/.local/state/...`, Windows 는 `%LOCALAPPDATA%\synergy-middle\`, macOS 는
`~/Library/Application Support/synergy-middle/`) 이고, 경로는 로그와 트레이 툴팁에 나옵니다. 파일이
50 MB 가 되면 스스로 멈춥니다. 초당 이동 3500개면 10분쯤입니다.

기록에는 시각만 들어갑니다. 서버에서 한 번 읽을 때마다의 도착 시각과 그 안의
이동 수, 박자보다 얼마나 늦게 보냈는지, 클라이언트가 덜 읽어 붙잡아 둔 이동,
adaptive 표본과 레이트 변경입니다. 마우스 버튼, 휠 같은 다른 메시지는 4글자 코드만
남깁니다. 키보드 메시지는 시각만으로도 타이핑 리듬이 드러나서 아예 남기지 않고,
클립보드 내용과 커서 좌표도 쓰지 않습니다.

`scripts/trace-summary.py` (릴리즈 압축 파일과 소스 트리에 있음, Python 3 표준
라이브러리만 사용)는
읽기 사이 간격, 한 번에 읽힌 이동 수, 보낸 시각의 늦음, 데스크톱 밀림 비율을
출력합니다.

```sh
python3 scripts/trace-summary.py ~/.local/state/synergy-middle/trace-*.tsv
```

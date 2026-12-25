# LanShare 2.4.1 · Windows x64

[下载图形版](https://github.com/YerayL/LanShare/releases/download/v2.4.1/LanShare-2.4.1-windows.exe) · [下载命令行版](https://github.com/YerayL/LanShare/releases/download/v2.4.1/LanShare-2.4.1-cli.exe) · [旧版 2.1](https://github.com/YerayL/LanShare/releases/download/v2.1/LanShare-2.1-rust.exe) · [2.0 历史发布](https://github.com/YerayL/LanShare/releases/tag/v2.0)

## 图形界面

双击 EXE 打开原生 Windows 窗口，无需安装运行库。把文件夹或单个文件拖到窗口中，确认权限后点「开始共享」。首次运行时如需允许防火墙访问，请只选择可信的专用网络。

- 发送文件时保留默认的只读模式。接收文件时先选择文件夹并关闭只读模式，此时也会允许重命名和软删除。单个文件始终只读。
- 扫码和「复制链接」都包含口令。也可以在浏览器输入窗口中的地址，再手动输入口令。HTTP 传输未加密，请只在可信局域网使用。
- 「在浏览器打开」通过本机回环地址预览共享页。有多个局域网地址时，点击二维码下方的地址切换网络。二维码和复制链接始终使用新选的地址。
- 手动选中的网卡标识和 IP 单独保存在 `%LOCALAPPDATA%\LanShare\last-network.txt`，不保存口令或完整链接。下次共享优先使用相同网卡的当前地址。网卡暂时断开时改用其他可用地址，重新连接后自动切回。关闭程序后可删除此文件清除选择。
- 图形版和命令行版都会从自动显示的地址中排除 Hyper-V 和 vEthernet 网卡。监听范围不受影响，命令行仍可使用 `--bind` 指定监听地址。
- 最小化或点「收至托盘」保持服务运行。单击托盘图标恢复窗口，右键可复制链接、停止或退出。停止共享会断开现有传输并刷新口令。
- 首次默认使用 18000，可输入 1024–65535。若首选端口无法绑定，系统会自动分配空闲端口。请以窗口中的实际地址为准。图形模式只接受私有 IPv4、链路本地地址和本机回环连接。
- 每次成功启动后，把实际端口和文件或目录路径保存在 `%LOCALAPPDATA%\LanShare\last-share.bin`。再次打开时预填这两个选项，默认只读并生成新口令，需要手动开始共享。只更改输入或选择其他内容不会覆盖上次记录。路径失效时保留端口，等待重新选择。关闭程序后删除这个文件即可清空记录。
- 网页删除的内容存放在共享根目录的 `.lanshare_trash` 下，文件名带有时间前缀。请通过本地文件管理器恢复。

## 命令行兼容

双击命令行版或在图形版加 `--cli` 进入交互模式。命令行默认端口为 18000，不读写图形版历史。首选端口绑定失败时，程序保持原监听地址，自动分配可用端口并打印实际地址。也可以指定 `--port 0` 让系统直接分配。

直接传入路径和端口会启动命令行服务。此模式延续 2.1 的默认设置，**共享文件夹允许写入且没有口令**。只发送文件时建议同时指定 `--readonly` 和 `--key`。

```bat
LanShare-2.4.1-windows.exe --gui "D:\共享"
LanShare-2.4.1-windows.exe --cli
LanShare-2.4.1-cli.exe "D:\电影" 18000 --key 835124 --readonly
LanShare-2.4.1-cli.exe "D:\接收" 9000 --key 835124
LanShare-2.4.1-cli.exe "D:\文件.zip" 18080 --bind 127.0.0.1
```

| 参数 | 作用 |
| --- | --- |
| 无参数 | 图形版打开窗口，命令行版进入交互模式 |
| `--gui [路径]` | 打开窗口，提供路径时优先使用此路径 |
| `--cli` | 进入交互式命令行，按提示输入路径及端口 |
| `-p, --path`、`--port` | 显式指定路径和端口 |
| `--bind` | 指定监听地址，默认所有 IPv4 接口 |
| `--key` | 设置口令，访问链接带 `?k=口令` |
| `--readonly`、`--ro` | 禁用写入 |
| `--quiet` | 不打印每次请求的日志 |
| `-h, --help` | 查看帮助 |

独立命令行版会让终端等待程序结束。图形版使用 Windows 图形子系统。需要 CMD 等待命令执行结束时，可用 `start /wait "" LanShare-2.4.1-windows.exe --cli`。

## 网页与接口

Windows 与 Android 使用[同一份网页](../android/app/src/main/assets/index.html)，编译时内嵌。页面支持筛选、每页 100 项、跨目录多选、拖放和文件夹上传。上传重名时自动添加序号，浏览器无法提交空文件夹。

| 请求 | 用途 |
| --- | --- |
| `GET /?p=/` | 文件管理页。命令行单文件模式保留 `GET /` 直接下载 |
| `GET /__api/list?p=/` | 文件名、类型、字节数、修改时间和读写能力 |
| `GET /f?p=/a.txt` | 下载单文件，支持 Range，兼容原有 `/a.txt` 路径 |
| `GET /__api/zip?p=/a&p=/b&n=files.zip` | 多选流式打包，一次最多选择 200 项，合计最多 2,000 个条目 |
| `POST /__api/upload?d=/` | multipart 文件字段 `f`，每个文件前可带相对目录字段 `rel`，最多 32 层 |
| `POST /__api/rename` | `{"p":"/a.txt","n":"b.txt"}` |
| `POST /__api/delete` | `{"paths":["/a","/b"]}`，每次最多 500 项 |

使用窗口显示的 IP 和端口作为 Host，路径按 UTF-8 编码。启用口令时下载和接口请求须带 `k` 参数。命令行等客户端发送 POST 请带 `X-LanShare: 1` 和 `Content-Length`，浏览器需同源。JSON 请求体上限为 1 MiB。

## 实现要点

- **手写 ZIP**：`stored`（method 0）方式边读边写，局部头带 `0x0808`（数据描述符 +
  UTF-8 文件名），写完补 `0x08074b50` 描述符；CRC32 用 `const fn` 在编译期生成查表。
  中央目录按需写 ZIP64 extra（tag `0x0001`），条目数 > 0xFFFE 或偏移 ≥ 4 GB 时再补
  ZIP64 EOCD + locator。
- **multipart 流式解析**：`begin()/headers()/stream_to()` 三段式，只保留分隔符长度的
  尾巴做匹配，内存恒定；文本字段（`rel`）限长 4 KiB，超出即视为无效。
- **网卡枚举**使用 `GetAdaptersAddresses` 读取在线网卡的标识、别名、描述和 IPv4 地址。按网卡名称和描述过滤 Hyper-V 后，再将可用的默认出口排到首位。
- **JSON**：自写迷你解析器（对象/数组/字符串/数字/true/false/null，含 `\uXXXX`）。
- **安全**：拒绝 `..`、反斜杠、NUL，真实路径二次校验防软链接逃逸；文件名校验；
  `.lanshare_trash` 一律拒绝访问。

## 编译与回归测试

在装有 Rust stable、MSVC x64 C++ Build Tools 和 Windows SDK 的电脑上，打开 x64 Native Tools Command Prompt。保留仓库内的 Android 资源路径，在 `rust` 目录中执行以下命令。

```bat
cargo test --locked
cargo build --release --locked
copy /Y target\release\LanShare.exe ..\dist\LanShare-2.4.1-windows.exe
cargo test --locked --features console
cargo build --release --locked --features console
copy /Y target\release\LanShare.exe ..\dist\LanShare-2.4.1-cli.exe
```

MSVC 构建静态链接 CRT。两种构建使用同一个输出文件名，请在下一次构建前复制产物。图形界面使用 Win32、GDI+ 和本地二维码编码，无需 WebView。第三方许可见 [THIRD_PARTY.txt](THIRD_PARTY.txt)，也嵌入 EXE 的资源中。

以下命令在仓库根目录执行，使用 Python 3 标准库测试 `dist/` 中的两个 Windows 版本，只监听本机回环地址。

```bat
python rust/tests/features.py
python rust/tests/extra.py
python rust/tests/directory.py
python rust/tests/ports.py
python rust/tests/zip64.py
```

前三组分别覆盖 102 项文件与网页操作、31 项并发与权限等补充场景、13 项目录上传行为。第四组验证两个版本的默认端口、占用回退和实际下载。最后一组会写入一个超过 4 GiB 的测试文件及其 ZIP，检查文件大小和 CRC，需额外预留约 9 GiB 空间。

# LanShare Android 2.4.1

[下载 2.4.1 正式版](https://github.com/YerayL/LanShare/releases/download/v2.4.1/LanShare-2.4.1-android.apk) · [下载 2.2 旧版](https://github.com/YerayL/LanShare/releases/download/v2.3/LanShare-2.2-android.apk)

手机作为 HTTP 服务器。应用使用系统文件选择器，无需「所有文件访问权限」。共享期间前台服务提供停止按钮，系统或用户终止服务后不会自动恢复共享。

## 安装与升级

- 已安装 2.2 正式版的用户可直接安装 2.4.1 正式版，无需卸载。两版包名均为 `io.github.yerayl.lanshare`，使用同一张发布证书。
- 如果手机上显示「LanShare 测试版」，安装正式版后请打开「LanShare」并重新选择共享内容。两个应用可以并存，文件授权和共享记录各自独立。
- 如需继续使用测试版，[2.4.1 预览版](https://github.com/YerayL/LanShare/releases/download/v2.4.1/LanShare-2.4.1-preview.apk) 仍可覆盖更新 2.4 预览版。

## 二维码网络

从 2.4.1 开始，点击二维码下方的局域网地址会记住网卡和所选 IP。下次共享时自动选回，地址变化后使用同一网卡的新地址。网络断开时临时使用其他网络，重新连接后自动恢复。没有可用地址时等待网络连接。二维码、复制链接、分享链接和通知显示的地址保持一致。不会保存旧口令或二维码。

## 端口与文件选择

- 首次启动默认端口为 18000，允许输入 1024–65535。绑定失败时由系统自动分配可用端口，地址和二维码使用实际端口。
- 仅在共享成功启动后更新记录。下次打开会预填实际端口以及上次共享的文件夹或单个文件，默认只读，生成新口令。只选择内容或编辑端口不会改变记录。
- 系统文件选择器需要授予持久访问权限。授权失效、文件已移动或存储服务只允许临时访问时，请重新选择。

## 构建与测试

在 Android Studio 中打开本目录，或使用 JDK 17、Android SDK Platform 35 和 Build Tools 35.0.0。在环境变量 `ANDROID_HOME` 或未纳入版本控制的 `local.properties` 中指定 SDK 路径。

```bat
gradlew.bat testDebugUnitTest lintDebug assembleDebug
gradlew.bat assembleRelease
```

macOS 和 Linux 使用 `./gradlew`。首次构建需要联网下载依赖。产物在 `app/build/outputs/apk/`。Debug 包使用调试签名，应用名为「LanShare 测试版」，包名为 `io.github.yerayl.lanshare.preview`，可与正式版同时安装。Release 构建输出未签名 APK，需用自己的密钥签名。

```text
apksigner sign --ks release.p12 --out LanShare.apk app/build/outputs/apk/release/app-release-unsigned.apk
apksigner verify --min-sdk-version 21 --verbose --print-certs LanShare.apk
```

发布更新必须沿用原签名。不要将私钥、密码或本地 SDK 路径提交到仓库。官方包的签名证书 SHA-256 为 `37bce0fa7744e2dd588baa60d504f0ad80ec28897a1f4a6c94abea083e2af943`。

## 兼容范围

- 最低 API 21，目标 API 35。Java 代码与网页资源内置于通用 APK，不依赖特定 CPU 架构或 Google Play 服务。
- 文件夹采用 `ACTION_OPEN_DOCUMENT_TREE`，单文件采用 `ACTION_OPEN_DOCUMENT`。文件夹支持的写入操作由系统存储服务决定。部分云盘无法提供大小、随机读取或移动操作，建议选本机文件夹。
- Android 5 和 6 不支持系统文档移动，关闭删除功能。Android 7 及以上先检查移动能力，失败时不会退回到永久删除。
- 只展示私有 IPv4 地址，网络发生变化时自动刷新。连接失败时请检查两台设备是否互通、路由器是否启用了客户端隔离，或尝试热点。
- 应用需要网络和前台服务权限。`CHANGE_NETWORK_STATE` 用于满足联网设备前台服务的启动条件。Android 13 起可以选择是否允许通知，拒绝后请到应用内停止共享。

## 接口

路径从共享根目录 `/` 开始。查询参数按 UTF-8 编码。设置口令后，接口和下载请求都需携带 `k`。网页直接使用手机显示的 IP 和端口。非浏览器客户端发 POST 时加 `X-LanShare: 1` 和 `Content-Length`，不接受分块请求体。

| 请求 | 内容 |
| --- | --- |
| `GET /?p=/` | 浏览器页面 |
| `GET /__api/list?p=/` | 返回 `readonly`、`canTrash` 和 `items`，每项含 `name`、`dir`、`size` 和毫秒时间戳 `modified` |
| `GET /f?p=/a.txt` | 下载，已知大小时支持单段 Range |
| `GET /__api/zip?p=/a&p=/b&n=files.zip` | 流式 ZIP，最多选择 200 项，含子目录最多 2,000 条目 |
| `POST /__api/upload?d=/` | multipart 文件字段 `f`，其前可带相对目录字段 `rel`，最多 32 层 |
| `POST /__api/rename` | `{"p":"/a.txt","n":"b.txt"}` |
| `POST /__api/delete` | `{"paths":["/a","/b"]}`，最多 500 项，检查返回的 `failed` 列表 |

JSON 请求体上限为 1 MiB。只读模式和单文件共享拒绝所有写入。目录列表每页显示 100 项，筛选会搜索当前目录的所有条目。

## 测试覆盖

- `ShareServerTest` 使用本地套接字验证 HTTP 接口、授权、边界处理和流式传输。
- `SafStorageTest` 在 Robolectric 的 API 21 与 35 上模拟系统文档服务，验证授权范围、上传、重名、软删除、端口自动分配、成功记录恢复和前台服务的启停。
- `MainActivityTest` 在同样的两个系统版本上验证文件选择、端口校验、链接切换和二维码解码。

# LanShare Android 2.2

手机作为 HTTP 服务器。应用使用系统文件选择器，无需「所有文件访问权限」。共享期间前台服务提供停止按钮，系统或用户终止服务后不会自动恢复共享。

## 构建与测试

在 Android Studio 中打开本目录，或使用 JDK 17、Android SDK Platform 35 和 Build Tools 35.0.0。在环境变量 `ANDROID_HOME` 或未纳入版本控制的 `local.properties` 中指定 SDK 路径。

```bat
gradlew.bat testDebugUnitTest lintDebug assembleDebug
gradlew.bat assembleRelease
```

macOS 和 Linux 使用 `./gradlew`。首次构建需要联网下载依赖。产物在 `app/build/outputs/apk/`。Debug 包使用调试签名。Release 构建输出未签名 APK，需用自己的密钥签名。

```text
apksigner sign --ks release.p12 --out LanShare.apk app/build/outputs/apk/release/app-release-unsigned.apk
apksigner verify --min-sdk-version 21 --verbose --print-certs LanShare.apk
```

发布更新必须沿用原签名。不要将私钥、密码或本地 SDK 路径提交到仓库。官方包的签名证书 SHA-256 为 `37bce0fa7744e2dd588baa60d504f0ad80ec28897a1f4a6c94abea083e2af943`。

## 兼容范围

- 最低 API 21，目标 API 35。Java 代码与网页资源内置于通用 APK，不依赖特定 CPU 架构或 Google Play 服务。
- 文件夹采用 `ACTION_OPEN_DOCUMENT_TREE`，单文件采用 `ACTION_OPEN_DOCUMENT`。文件夹支持的写入操作由系统存储服务决定。部分云盘无法提供大小、随机读取或移动操作，建议选本机文件夹。
- Android 5 和 6 不支持系统文档移动，关闭删除功能。Android 7 及以上先检查移动能力，失败时不会退回到永久删除。
- 只展示私有 IPv4 地址，网络发生变化时自动刷新。端口可选 1024–65535，默认 8000，遇到占用最多尝试后续 20 个端口。连接失败时请检查两台设备是否互通、路由器是否启用了客户端隔离，或尝试热点。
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
- `SafStorageTest` 在 Robolectric 的 API 21 与 35 上模拟系统文档服务，验证授权范围、上传、重名、软删除和前台服务的启停。
- `MainActivityTest` 在同样的两个系统版本上验证文件选择、端口校验、链接切换和二维码解码。

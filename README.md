# LanShare

在电脑或手机上选一个文件夹，同一局域网内的其他设备扫码就能用浏览器收发文件。也可以只分享一个文件。接收端无需安装应用。

| 共享设备 | 下载 | 说明 |
| --- | --- | --- |
| Windows x64 | [2.4.1 图形版](https://github.com/YerayL/LanShare/releases/download/v2.4.1/LanShare-2.4.1-windows.exe) · [2.4.1 命令行版](https://github.com/YerayL/LanShare/releases/download/v2.4.1/LanShare-2.4.1-cli.exe) | [Windows 版说明](rust/README.md) |
| Android 5.0 及以上 | [2.4.1 正式版 APK](https://github.com/YerayL/LanShare/releases/download/v2.4.1/LanShare-2.4.1-android.apk) · [2.2 旧版 APK](https://github.com/YerayL/LanShare/releases/download/v2.3/LanShare-2.2-android.apk) | [Android 版说明](android/README.md) |
| Windows 旧版 | [LanShare 2.1 命令行 EXE](https://github.com/YerayL/LanShare/releases/download/v2.1/LanShare-2.1-rust.exe) | [2.0 及其他历史版本](https://github.com/YerayL/LanShare/releases) |

[最新发布及校验值](https://github.com/YerayL/LanShare/releases/latest) · [仓库内安装包](dist/)

**Android 升级**　2.4.1 正式版沿用 2.2 的签名，可以直接覆盖安装，无需卸载。若手机上显示「LanShare 测试版」，安装正式版后请打开「LanShare」并重新选择共享内容。两个应用可同时保留，文件授权和共享记录各自独立。

**请只在可信局域网使用。** 文件和口令通过明文 HTTP 传输。二维码和复制的链接包含口令，请只交给接收人。传完后请停止共享。

## 切换二维码使用的网络

从 2.4.1 开始，Windows 图形版和 Android 版会记住手动选择的网络。共享后，点击二维码下方的地址即可切换。下次共享时优先使用这张网卡的当前地址，端口和口令以本次共享为准。网卡断开时临时使用其他可用网络，重新连接后自动切回。

Windows 图形版和命令行版的自动地址列表会隐藏 Hyper-V 虚拟网卡，包括默认交换机和 WSL 的 vEthernet 地址。正常的 Wi-Fi 和有线网卡不按 IP 网段排除。此设置只影响显示的地址，不限制监听接口。

## 端口和上次共享

从 2.4 开始，首次使用端口 **18000**。如果端口被占用、被系统保留或无法绑定，程序会在同一监听地址上请求系统分配可用端口。请使用启动后显示的地址、链接或二维码。

Windows 图形版和 Android 版会记住上次**成功启动**的实际端口和文件夹或单个文件。再次打开时，先核对内容，再点击「开始共享」。两端都默认只读，重新生成口令，不会自动开始共享。文件已移动或授权失效时请重新选择。命令行独立运行，不读写图形界面的记录。

## 从 Windows 共享

<p>
  <img src="rust/screenshots/setup.png" alt="Windows 上选择文件夹、端口、口令和只读模式" width="340">
  <img src="rust/screenshots/sharing.png" alt="开始共享后显示二维码和访问地址" width="340">
</p>

1. 双击 EXE，把一个文件夹或单个文件拖进窗口，也可以点按钮选择。
2. 要发送文件，保留默认的只读模式和随机口令即可。要接收上传，选择文件夹后关闭只读模式，此时也会允许重命名和软删除。
3. 点「开始共享」。让另一台设备扫码，或点「复制链接」发送地址。若有多张网卡，点击地址即可切换二维码。
4. 点「在浏览器打开」可在本机预览。最小化后共享会继续，右键托盘图标可复制链接、停止共享或退出。

双击命令行版可直接进入交互模式。图形版加 `--cli` 也可进入交互模式。**命令行共享文件夹默认可写且没有口令**，建议显式指定权限和口令。更多参数见 [Windows 版说明](rust/README.md)。

```bat
LanShare-2.4.1-cli.exe "D:\共享" 18000 --key 835124 --readonly
LanShare-2.4.1-windows.exe --gui "D:\接收"
```

## 从手机共享

<p>
  <img src="android/screenshots/setup.png" alt="Android 5.0.2 上选择共享内容、端口和口令" width="255">
  <img src="android/screenshots/sharing.png" alt="开始共享后显示二维码和局域网地址" width="255">
</p>

1. 让两台设备连上同一个 Wi-Fi，也可以让另一台设备连手机热点。
2. 打开 LanShare，点「选文件夹」或「选单个文件」，在系统选择器中授权。若系统不允许选存储根目录或「下载」根目录，请新建一个子文件夹。
3. 保留默认的只读模式和随机口令即可发送文件。要接收上传，请选择可写文件夹并关闭只读模式。
4. 点「开始共享」。另一台设备扫码即可打开，或在浏览器输入屏幕上的地址，再输入口令。显示多条地址时点选对应的网络可切换二维码。
5. 传完后在应用或通知栏点「停止共享」。部分系统会在锁屏后限制后台网络，传输大文件时建议保持应用在前台。

## 功能与差异

两端共用同一份网页，支持目录浏览、名称过滤、单文件下载、文件夹和多选 ZIP 打包、多文件及文件夹上传、重命名、只读模式和自动选择可用端口。上传重名会加序号，浏览器不会上传空文件夹。下载支持 HTTP Range，安卓端需要存储服务能提供文件大小。

| 功能 | Android | Windows |
| --- | --- | --- |
| 默认权限 | 只读，随机六位口令 | 图形界面只读，随机六位口令 |
| 共享范围 | 系统授权的文件夹或单文件 | 拖入或选择文件夹、单文件 |
| 单文件 | 在只读列表里显示该文件 | 图形界面显示文件页，命令行根地址直接下载 |
| 软删除 | Android 7.0 及以上且存储服务支持移动 | 支持 |
| 恢复文件 | 在共享根目录的 `.lanshare_trash/时间戳/` 中找到原文件 | 在 `.lanshare_trash/` 中找到带时间前缀的文件 |
| 大文件打包 | Android 5/6 会拒绝接近 4 GiB 或大小未知的打包任务，可单独下载 | 支持 ZIP64 |

回收站不对网页开放。恢复时请使用设备上的文件管理器并开启「显示隐藏文件」。单次 ZIP 最多 2,000 个条目，较大的目录请分批打包。

## 版本记录

- **2.4.1** 记住二维码选用的网络，网卡重新连接时自动恢复。自动列出的地址会排除 Hyper-V 虚拟网卡。
- **2.4** 默认端口改为 18000，绑定失败时由系统自动分配。Windows 图形版和 Android 版记住上次成功共享的内容及实际端口，另提供独立的 Windows 命令行版。
- **2.3** 新增 Windows 图形界面、拖放、二维码、托盘和复制链接。两端共用网页，保留旧版下载。
- **2.2** 新增 Android 版，支持扫码、后台共享和系统文件授权。电脑端保留 Rust 2.1，停止分发 Python 版。
- **2.1** 显示多网卡地址，支持上传文件夹。
- **2.0** 增加打包下载、多选、上传、重命名、软删除和只读模式。
- **1.0** 目录浏览、文件下载与断点续传。

## 许可

项目采用 [MIT 许可](LICENSE)。[Windows 第三方许可](rust/THIRD_PARTY.txt)涵盖 Win32 绑定和二维码库。Android 版使用 [ZXing Core](android/app/src/main/assets/ZXING-LICENSE.txt) 生成二维码。

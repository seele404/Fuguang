# 浮光 · 手机与服务器

## Linux

在 Linux 主机或同架构构建机安装 Rust stable、gcc、pkg-config 和 Git。低内存实例推荐在另一台 Linux 上编译，仅复制服务端文件。SQLite 静态编入，手机页面随程序发布。无需在服务器安装 Slint。

在仓库根目录执行以下 Linux 命令。

```sh
cargo build --locked --release -p fuguang-server -j 1
sudo useradd --system --home /var/lib/fuguang --shell /usr/sbin/nologin fuguang
sudo install -m 755 target/release/fuguang-server /usr/local/bin/
sudo install -m 644 deploy/fuguang.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now fuguang
sudo journalctl -u fuguang -n 15
```

首启输出随机 Token，保存在 /var/lib/fuguang/data/token。日志也含密钥，限制读取权限。可预先用 sudoedit 创建权限 600 的 /etc/fuguang.env，写入 FUGUANG_TOKEN=自选高强度随机值，重启生效。数据库与图片位于 /var/lib/fuguang/data，备份时停止服务并复制整个目录。

## HTTPS 与 Android

1. 安装 Caddy 2，开放公网 TCP 80、443。将模板中的 203.0.113.42 换成实际公网 IPv4，例如 1.2.3.4.sslip.io。确认该主机名解析到服务器且可从公网访问。将站点块加入 /etc/caddy/Caddyfile，运行 sudo systemctl reload caddy。Caddy 自动尝试申请和续期免费证书，受 DNS 可用性及 CA 频率限制影响。
2. Android Chrome 打开 https://你的IP.sslip.io/，展开连接设置，粘贴 Token 并保存。用「拍一张」直拍，或选择截屏。输入内容和空格分隔的 #标签 后可直接记一句，也可先输入再选图。
3. Chrome 菜单选择「添加到主屏幕 → 安装」，从图标打开一次并联网。系统截屏后选「分享 → 浮光」。分享文件先存浏览器 Cache Storage，上传成功才移除。失败时留在页面点重试。需 Chrome 支持 Web Share Target 且以应用方式安装，普通网址快捷方式无法注册分享目标。
4. 仅在可信隔离局域网测试时可将 FUGUANG_BIND 改为 0.0.0.0:8787，手机访问 http://局域网IP:8787。明文 HTTP 会暴露 Token 和内容，不能在公网使用，也无法在普通 IP 启用 Service Worker 和分享目标。桌面设置填同一根地址和 Token。

## iPhone 快捷指令

新建三个快捷指令，按下列顺序添加操作。「获取 URL 内容」均点展开，将方法设为 POST，在标头加入 Authorization，值是 Bearer、一个空格、实际 Token。地址替换成自己的 HTTPS 站点。

* **文字**　在详情中打开「在共享表单中显示」，接收文本和 URL。「从输入中获取文本」选快捷指令输入，再添加「获取 URL 内容」指向 /notes，正文选 JSON。文本字段 content 绑定上一步文本，source_device 填 mobile_screenshot，source_app 填 iOS 分享。也可把第一步换成「询问输入」。
* **拍照**　「拍照」选后置、1 张 →「转换图像」选 JPEG →「获取 URL 内容」指向 /upload，正文选「表单」。添加文件字段 file，值绑定转换后的图像。添加文本字段 collect 填 1、source_device 填 mobile_camera。可添加 content 填批注或 #标签。
* **截屏**　复制拍照指令，移除拍照，在共享表单接收图像。「转换图像」输入改为快捷指令输入，格式 PNG，source_device 改为 mobile_screenshot。截屏预览点分享，选择此指令。
* 末尾添加「获取字典值」读取响应 id，再「显示结果」确认。一次传一张，整个请求上限 20 MiB。HEIC 先转 JPEG。不要公开包含 Token 的快捷指令。

## 协议

除静态网页外均要求 Authorization 头。POST /notes 接收完整 Note 或仅 content，返回规范化记录。PATCH /notes/{id} 支持 status、tags、reflection，DELETE 同路径创建墓碑。GET /notes?q=词&tag=标签 默认倒序、排除墓碑，带 since=0 后按 updated_at 升序返回含墓碑的变更，可传 limit，每页用最后一条时间继续。POST /upload 为 multipart，只有 file 时返回两个文件名，增加 collect 时同时入库。GET /assets/{文件名} 返回 WebP。

单人单服务器使用。同一 ID 后提交到服务器的版本覆盖旧版本，离线编辑不做字段合并。手机文字借用 mobile_screenshot 枚举，来源应用补充区分。桌面使用本机账户下明文配置，浏览器使用 localStorage。请只在可信设备上使用。
# 发布

当前服务端独立构建，版本来自根 Cargo.toml。完成单仓与 PostgreSQL 检查后，运行 **Build server image**。留空 `release_tag` 只构建候选镜像；工作流检查镜像能连接数据库、响应健康检查并提供内置账号主页。

正式发布时填写已存在的 `release_tag`。工作流按该标签构建并核对版本，归档镜像、镜像清单、第三方许可、LICENSE、NOTICE 和 SHA256SUMS。只有草稿上传作业可以写 Release；它不替换已公开的版本，不自动打标签、发布或部署。公开前附兼容清单，将其 SHA-256 加入同一份 SHA256SUMS；公开后将同一清单保存在 `server/deploy/releases/`，并更新 [compatibility.json](../server/deploy/compatibility.json) 的 `publishedRelease`。

## 既有版本

[0.1.2 稳定版](https://github.com/NingCold/llm-nest-server/releases/tag/v0.1.2)的镜像内含 Web 0.1.2。各组件的首发版本和产物见[兼容清单](../server/deploy/releases/0.1.2.json)；后续补发的[同版 Android 签名 APK](https://github.com/NingCold/llm-nest-app/releases/tag/v0.1.2)可从移动端发布页下载。此前的 [alpha.12 镜像](https://github.com/NingCold/llm-nest-server/releases/tag/v0.1.1-alpha.12) 配套 Web alpha.13。[实际内网站点版本](https://github.com/NingCold/llm-nest/blob/main/docs/project/current.md#现在使用的是哪个版本)另行记录。

## 源码与协议包

server 和 social 采用 [Apache-2.0](../LICENSE)，共用本仓库的 [NOTICE](../NOTICE)。[连接器](https://github.com/NingCold/llm-nest-connect)在独立仓库以 Apache-2.0 分发，使用方固定 Git 提交。

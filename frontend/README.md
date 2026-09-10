# Ait Frontend

前端文档已迁至 [../docs/frontend.md](../docs/frontend.md)：技术栈、页面路由、构建命令与 ECharts 集成说明都在那里。

工具链（wasm target、trunk、leptosfmt）由仓库根目录的 `scripts/install_rust_wasm.sh` 安装，
默认装到 `cargo` 所在的 bin 目录（即在 PATH 上），可用 `CARGO_BIN` 覆盖。

常用命令：

```bash
bash ../scripts/install_rust_wasm.sh               # 装工具链
trunk watch                                        # 开发模式
leptosfmt src/                                     # 格式化 view! 宏
trunk build --release --cargo-profile release-wasm # 生产构建
```

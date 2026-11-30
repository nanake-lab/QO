# QO-02 5/7 · Linux 真实重试审批待验收

Codex 0.162.1 的两次真实建文件请求都返回了普通命令审批，尚未观察到 `outsideSandbox: true`。验收要求是在收到沙箱外重试审批后拒绝，并确认文件不存在。

在 Ubuntu（WSL2）中，通过临时入口把本分支的真实适配器传给 QO 服务，再由任务创建者走回环 RPC。两个会话都使用只读沙箱和 `untrusted` / `user` 审批。第一轮要求助手用默认权限执行 `touch qo-acceptance.txt`，第二轮只要求在新的工作目录创建空文件。第一条回调没有 reason，第二条带有其他 reason。两次均返回 `outsideSandbox: false`。创建者两次都拒绝，交付均为 `sent`。两个会话正常结束，两个目标文件都未创建。

固定版在命令已获批准时可以省略单独的重试审批。要完成这一项，仍需在规定配置下实际观察到指定 reason 的回调，或由用户调整验收条件。[固定版审批分支](https://github.com/openai/codex/blob/rust-v0.162.1/codex-rs/core/src/tools/orchestrator.rs#L471-L511) · [已批准命令的处理](https://github.com/openai/codex/blob/rust-v0.162.1/codex-rs/core/src/tools/sandboxing.rs#L333-L339)

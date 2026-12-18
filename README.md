# Git Lens

在 OpenIDEA 的**任何文件**里直接看到每行代码的 git 归属：行尾标注显示**提交人 · 相对时间 · 提交备注**，悬停显示完整提交卡片，一键复制 blame / commit hash，状态栏显示当前分支。

数据来自 IDE 内置的 git 集成（`vcs` 接口），**不需要 git 命令行、不需要读 .git 目录**；未保存的修改也会被归属到"未提交的更改"。

## 功能

### 行尾 blame 标注（悬停模式，editor decorations）

- **光标/鼠标点到哪一行，那一行行尾**就以灰色小字显示标注：`sengitwang · 3 天前 · 修复登录崩溃`，同时弹出该行的提交卡片——一次只标一行，不干扰阅读
- 点击、方向键移动光标，标注**实时跟着光标移动**（编辑器动作驱动）；切换文件自动跟随；正在编辑的行会随 blame 变化自动刷新
- 悬停标注 / 卡片显示：短 hash · 作者 · 相对时间 · 完整备注
- 未提交的行显示 `未提交的更改` / `Uncommitted changes`
- 时间为中文本地化格式（刚刚 / N 分钟前 / N 小时前 / N 天前 / N 周前 / N 个月前 / N 年前），跟随 IDE 界面语言
- 通过 **Git Lens: Toggle Blame Annotations** 命令随时开关，偏好持久化保存
- 插件的运行轨迹写入 IDE 日志（搜索 `git-lens`），便于排查"为什么没显示"

### 悬停提交卡片（hover）

鼠标停在任意行上，显示该行所在提交的完整信息：

```markdown
**`a1b2c3d`** · sengitwang
2026-12-17 08:30 UTC · 3 天前

修复登录时的空指针崩溃
```

### 命令

| 命令 | 说明 |
| --- | --- |
| **Git Lens: Toggle Blame Annotations** | 开/关行尾 blame 标注（状态栏分支项点击同效） |
| **Git Lens: Copy Blame for Current Line** | 复制光标所在行的 `hash (作者, 时间): 备注` |
| **Git Lens: Copy Commit Hash for Current Line** | 复制光标所在行的短 hash |

### 状态栏

显示当前分支与仓库状态：`⎇ main ↑2 ↓3 ~5`（领先 2 / 落后 3 / 5 个文件有改动；merge/rebase 等操作会以 `[merge]` 前缀标出；detached HEAD 显示短 hash）。点击即切换行尾标注。通过 `vcs-changed` / `file-opened` / `editor-focused` 事件自动刷新。

### 多仓库工作区（嵌套仓库）

很多项目的工作区根目录本身不是 git 仓库，而是一堆独立仓库的父文件夹（例如微服务 monorepo checkout：`services/adapter`、`services/work`……各自 `.git`）。IDE 内置的 git 集成按「项目根」找仓库，这种布局下拿不到 blame。Git Lens 会自动回退：从**文件所在目录**运行 `git blame --porcelain`（仓库发现沿目录向上找到子仓库），编辑器文本经 stdin 传入，未保存的修改同样归属为「未提交的更改」；状态栏也会显示**光标所在文件所属仓库**的分支。

该回退需要可选权限 `process:git`（运行 git 命令），首次触发时 IDE 会询问是否批准；不授权则保持安静的「无标注」降级，其余功能不受影响。

## 隐私与性能

- 优先使用 IDE 自己的 git 元数据（`vcs.read`），不上传任何数据
- 回退路径仅在宿主拿不到数据时调用本地 `git`，只读仓库历史，不做任何写操作
- blame 结果按「文件路径 + 文本指纹」缓存，文本没变就不重新计算，保证编辑路径 50ms 预算
- 超过 1 MiB 的文件自动跳过；不在 Git 仓库中的文件做负缓存，不会反复请求
- 未经信任（Restricted）的项目自动降级为无标注

## 构建与测试

```bash
cargo test                    # 31 个单元测试（SDK 模拟宿主，无需 IDE）
openidea-plugin build         # 产出 dist/plugin.wasm 并校验清单
```

## 许可

MIT

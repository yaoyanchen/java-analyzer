# crates/jsp

JSP 页面的切分与合成 Java 单元。**目前还没有接进 LSP**：这里只有纯函数和验证用的探针，
`java-analyzer` 的行为不受影响。

## 为什么这么做

JSP 是「HTML 外壳 + Java 片段 + EL 表达式」。分析 Java 片段不需要新的类型系统，
只需要把片段摆到分析器看得懂的位置上：

- **scriptlet**（`<% %>`）→ 空白对齐骨架：模板文本按 **UTF-16 宽度**替换成空格、保留换行，
  Java 文本原地保留，于是 (行, 列) 与 `.jsp` 完全一致，位置换算退化成「加一个常量行偏移」；
- **声明**（`<%! %>`）→ 类体成员，原样保留、行号不变；
- **表达式**（`<%= %>`）→ 方法体末尾的 `__out.print(expr);`，首行带列偏移；
- **指令**（`<%@ page import>`）→ 合成单元的 import；
- **静态 include**（`<%@ include file>`）→ 文本级闭包：被包含文件的 import 和声明对包含者可见。

## 验证过的数据（一个 207 页的遗留 webapp）

```
JSP 207 个（顶层页面 161 个）· scriptlet 124 段（245 行 Java）· 声明 0 · 表达式 197 · EL 946
位置映射不一致: 0
语法错误: 0
运行时 <jsp:include> 路径: 检查 156 处 · 找不到 0 个
```

```sh
cargo run -p jsp --bin jsp-probe -- --dir src/main/webapp
```

两条从真实语料里得到的规则，别改回去：

1. **`<jsp:include page>` 的相对基准是最终编译的顶层页面**，不是它所在的文件
   （静态 include 是文本拼接）。按文件解析会把 `template/Person.jsp` 里正确的
   `../../include/x.jsp` 报成缺失。
2. **文件名不能直接当类名**：`address-after-two.jsp` 要先换成合法标识符，否则每个页面
   7 条假语法错误。

## 模板里的 URL

引号里的 URL 字面量（`src`/`href`/`action`/JS 字符串）按 EL 切成字面段，取第一个以 `/` 开头的段，
截掉 `?query`、`#frag`，相对 webapp 根（含 `WEB-INF` 的目录）解析，命中真实文件就跳转 / 给链接 / 提供补全。

`${...}` 必须当作**模板文本**来处理：它把一段属性值切成 EL 段和字面段，引号和路径都要跨过它，
否则 `src="${ctx}/js/a.js"` 连引号都配不上对。

在一个 207 页、703 处 URL 字面量的真实 webapp 上：560 处落到文件，143 处是后端端点
（`/main.html`、`/api/...`），后者需要端点索引（见下）。

## 已知边界

- EL（`${}` / `#{}`）只切分，不解析、不推断（P1）；
- 静态 include 只合并指令和声明，不合并脚本作用域（跨文件写一半的 `if` 不处理）；
- `<%! %>` 与 include 闭包里的声明在本仓库的语料里是 0 个，只有单测覆盖。

## 接进 LSP 还差什么

按依赖顺序，每一步都能单独验收：

1. **开关**：`Config` 加 `jsp.enable`（默认 `false`），关掉时 LSP 与现在完全一致。
2. **注入**（`global_state`）：
   - `didOpen` / `didChange` 一个 `.jsp` → `jsp::page_unit` → 用
     `vfs.set_disk_contents(<module>/target/java-analyzer/jsp/<hash>.java, Some(source))`
     写进 VFS，路径由 `project_model::jsp_source_root(module.root)` 推算；
   - 同时保存 `PageUnit`（按页面路径索引），供位置换算用；
   - `host.apply_change(Change { files, kinds, .. })`，和磁盘文件走同一条路。
3. **入站映射**（`handlers`）：`.jsp` 的请求先把 (行, 列) 换成合成单元的位置
   （`PageUnit::to_synthetic`），再走原来的逻辑。先做这些 handler：
   `goto_definition` / `goto_declaration` / `goto_type_definition` / `goto_implementation`、
   `hover`、`completion`、`signature_help`、`document_highlight`、`references`。
4. **出站映射**：`NavFile` 落在合成单元上时换成 `.jsp` 的 URI 和行列
   （`PageUnit::to_original`）。入口是 `proto::nav_locations` 和 `goto_response`，
   两处集中改，不要散到每个 handler。
5. **诊断**：合成单元的诊断按块映射回 `.jsp`；落在前导行（import / 隐式对象）的丢弃。
   误报策略：scriptlet 里的未解析符号先不报（`session.getAttribute()` 这类取回 `Object`
   的用法会让类型检查噪声很大），只在用户显式开启严格模式时输出。
6. **不要改客户端路由**：`.jsp` 在支持落地前继续交给 HTML 语言服务；java-analyzer 目前
   会把 `.jsp` 当 Java 解析（`vfs/src/loader.rs` 只加载 `*.java`，但 didOpen 不看扩展名）。

## 验收

`jsp-probe --dir` 就是回归门禁：207 个页面必须保持
`语法错误 0 / 位置映射不一致 0 / 运行时 include 缺失 0`。
接进 LSP 后再加一个端到端测试：打开一个 JSP，在 scriptlet 里对 `Helper.foo` 求定义，
必须落到 `Helper.java`。

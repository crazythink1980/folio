# Metadata 语义 — `delete_version` 行为定义

> 本文定义 `MetadataStore::delete_version` 在三种场景下的**约定行为**，P3 WebDAV handler
> 与后续 GC 必须遵循此契约。实现见 `crates/folio-store/src/sqlite_meta.rs`。

## 0. 核心原则

- **块（block）按内容寻址、可被多个版本共享**（同一哈希只存一份）。
- **元数据删除与块回收解耦**：`delete_version` 只删除 *版本行 + 该版本的块引用（chunks）*，
  **绝不删除块文件本身**。孤儿块由独立的 **GC**（引用计数 / 标记清除）回收。
- `delete_version` 在**单个事务**内完成，且**幂等**（删除不存在的版本号不报错）。
- 任何已提交版本引用的块，在删除其它版本后必须仍然可读——这是硬不变量，集成测试
  （`tests/version_lifecycle.rs`）保证。

`delete_version` 的准确语义：

```
delete_version(version_id):
  事务内:
    DELETE FROM chunks  WHERE version_id = :id     -- 删除该版本的块引用
    DELETE FROM versions WHERE id        = :id     -- 删除该版本行
    -- 不动 blocks 表/块文件；不动 files 行；不动其它 versions
  commit
```

“current version” = 该文件 `id` 最大的版本；`get_manifest(file_id)` 返回它，不存在则 `None`。

## 1. 场景 A — 删单个版本（非 current）

例：文件有 v1、v2、v3（current=v3），删除 **v2**。

| 结果 | 行为 |
|---|---|
| 版本行 | v2 被删除；v1、v3 保留 |
| current | 仍是 **v3**（`get_manifest` 不变） |
| 块 | 不删除。被 v1/v3 共享的块继续有效；**仅被 v2 独有**的块变为“孤儿”，留待 GC 回收 |
| 可见性 | 对读取路径无影响（current 未变） |

```
delete_version(v2) -> current 仍 = v3；v3 的 manifest 完全可读
```

## 2. 场景 B — 删 current version

例：文件有 v1、v2（current=v2），删除 **v2**。

| 结果 | 行为 |
|---|---|
| 版本行 | v2 被删除；若存在更早版本，则其 `id` 最大者成为新 current |
| current | **回退到上一版本**：`get_manifest` 返回 v1 |
| 若删的是唯一版本 | `get_manifest` 返回 `None`（文件仍存在，但处于“无内容版本”状态） |
| 块 | 不删除；v2 独有块变孤儿，由 GC 回收；共享块保留 |
| 可见性 | 事务提交前旧 current 可见，提交后新 current 可见（不留中间态） |

```
delete_version(v2) -> get_manifest 回退到 v1
delete_version(v1)（唯一版本）-> get_manifest == None（files 行仍在）
```

> 注意：这**不是**“删除文件”。文件节点（`files` 行）保留，只是暂时没有可读版本。

## 3. 场景 C — 删文件

`delete_version` **不负责删除文件**，它只作用于单个版本。删除一个“文件”的完整语义是：

1. 删除该文件的**所有版本**（可逐一 `delete_version`，或未来提供的 `delete_file` 级联删除）；
2. 删除 `files` 中的该文件行（及其后代，`ON DELETE CASCADE`）；
3. 其**全部块**变为孤儿，由 GC 统一回收（本步骤不在元数据事务内完成）。

| 期望 | 正确做法 | 反例（错误） |
|---|---|---|
| 删除整个文件 | 删除所有版本 + 删除文件行 + 交由 GC 回收块 | 只对某个 `version_id` 调一次 `delete_version` —— 只会删掉一个版本，文件与其它版本仍在 |

**结论：一次 `delete_version` ≠ 删文件。** 删文件是“多个版本删除 + 文件行删除 + GC”的组合操作。

## 4. 与 `create_version` / `create_file_with_version` 的关系

- `create_version`：只新增版本与块引用，**不删除、不改动任何旧块**，可与 `delete_version`
  并发而互不破坏（各自单事务；块由 GC 协调回收）。
- `create_file_with_version`：在**单事务**内原子创建“文件 + 首个版本 + 块引用”，避免出现
  “有文件无版本 / 有版本无文件”的中间态；同样不删除任何旧块。

## 5. 场景速查表

| 场景 | 删除对象 | current 变化 | 块是否删除 |
|---|---|---|---|
| A 删单版本（非 current） | 该版本 + 其块引用 | 不变 | 否（独有块变孤儿→GC） |
| B 删 current version | 该版本 + 其块引用 | 回退到上一版本；无则 `None` | 否（同上） |
| C 删文件 | 所有版本 + 文件行（+GC） | 文件消失 | 否（全部块变孤儿→GC） |

## 6. 不变量（实现必须始终满足）

1. 删除任意版本后，**仍被其它已提交版本引用的块必须可读**。
2. `delete_version` 幂等；重复删除同一版本不报错、不产生副作用。
3. 元数据操作从不直接删除块文件；块回收只发生在 GC。
4. 事务提交前，删除结果对读取路径不可见（`get_manifest` 仍是旧 current）。

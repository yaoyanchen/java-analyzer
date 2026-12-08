//! JSP 页面的合成单元缓存与位置换算。
//!
//! 一个 `.jsp` 打开/修改后，这里存着它合成出的 Java 单元；合成文件放在模块的
//! `target/java-analyzer/jsp/` 下，内容只存在于 VFS 里（`set_disk_contents`），所以分析器把它当成
//! 普通工作区源码：模块、类路径、库解析全部照旧。
//!
//! 请求进来时先看是不是打开的 JSP 页面：是就把位置换算到合成文件，查完再把结果里的位置换回页面。
//! 这条链路只搬运位置，不碰分析逻辑。
//!
//! ## 列的口径
//!
//! [`jsp::PageUnit`] 的映射按 **UTF-16 列**（LSP 的默认口径）。客户端的编码可能是 UTF-8，所以
//! 一律先换成字节偏移、用 `jsp::line_col` / `jsp::offset_of` 换算，再回到 `Doc`（它按协商好的
//! 编码处理 LSP 的 `Position`），不直接拿 `Position::character` 当列号。

use std::{
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use ide::{FileId, FilePosition, NavFile, NavigationTarget};
use lsp_types as lsp;
use rustc_hash::FxHashMap;
use syntax::{TextRange, TextSize};

use crate::{
    global_state::Snapshot,
    proto::{self, Doc},
};

/// 页面是不是 JSP（`.jsp` / `.jspx` / `.jspf` / `.tag`）。
pub fn is_jsp_page(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("jsp" | "jspx" | "jspf" | "tag")
    )
}

/// 打开过的 JSP 页面 → 合成单元。页面关闭后条目删掉，合成文件也从 VFS 里撤掉。
#[derive(Default)]
pub struct JspUnits {
    pages: RwLock<FxHashMap<PathBuf, Arc<jsp::PageUnit>>>,
}

impl JspUnits {
    pub fn get(&self, page: &Path) -> Option<Arc<jsp::PageUnit>> {
        let pages = self.pages.read().unwrap_or_else(|e| e.into_inner());
        pages.get(page).cloned()
    }

    pub fn insert(&self, page: PathBuf, unit: Arc<jsp::PageUnit>) {
        let mut pages = self.pages.write().unwrap_or_else(|e| e.into_inner());
        pages.insert(page, unit);
    }

    pub fn remove(&self, page: &Path) {
        let mut pages = self.pages.write().unwrap_or_else(|e| e.into_inner());
        pages.remove(page);
    }
}

/// 合成文件的路径：`<module>/target/java-analyzer/jsp/<name>.java`。
pub fn synthetic_path(module_root: &Path, page: &Path) -> PathBuf {
    project_model::jsp_source_root(module_root).join(jsp::synthetic_file_name(page))
}

/// 页面对应的模块根：模块根是页面路径的最长前缀。
pub fn module_root(snap: &Snapshot, page: &Path) -> Option<PathBuf> {
    snap.project
        .modules
        .iter()
        .filter(|module| page.starts_with(&module.root))
        .max_by_key(|module| module.root.components().count())
        .map(|module| module.root.clone())
}

/// 一次请求落在 JSP 页面上时需要的全部东西。
pub struct Mapped {
    pub page: PathBuf,
    pub unit: Arc<jsp::PageUnit>,
    /// 页面文档：结果里的 origin 范围和最终位置都用它换算（按客户端协商的编码）
    pub page_doc: Doc,
    pub page_file: FileId,
    /// 合成文件里的位置，交给分析器
    pub synthetic: FilePosition,
}

/// 请求指向一个打开着的 JSP 页面时，把位置换算到合成单元。
///
/// `None` 表示照常走 Java 的流程（不是 JSP、没开 JSP 支持、合成单元还没生成，
/// 或者位置落在模板文本上——那里没有对应的 Java 代码）。
pub fn mapped_position(
    snap: &Snapshot,
    params: &lsp::TextDocumentPositionParams,
) -> Option<Mapped> {
    if !snap.config.user.jsp.enable {
        return None;
    }
    let page = proto::url_to_path(&params.text_document.uri).ok()?;
    if !is_jsp_page(&page) {
        return None;
    }
    let unit = snap.jsp.get(&page)?;
    let (page_file, page_doc) = {
        let vfs = snap.vfs.read().unwrap_or_else(|e| e.into_inner());
        let page_file = vfs.file_id(&page)?;
        drop(vfs);
        (page_file, snap.doc(page_file).ok()?)
    };
    // LSP 位置 → 页面字节偏移 → UTF-16 (行, 列)：不依赖客户端协商的编码
    let offset = usize::from(page_doc.offset(params.position));
    let (line, col) = jsp::line_col(&page_doc.text, offset);
    let (synth_line, synth_col) = unit.to_synthetic(line, col)?;
    let synth_offset = jsp::offset_of(&unit.source, synth_line, synth_col)?;
    let module_root = module_root(snap, &page)?;
    let synthetic_path = synthetic_path(&module_root, &page);
    let synthetic_file = {
        let vfs = snap.vfs.read().unwrap_or_else(|e| e.into_inner());
        vfs.file_id(&synthetic_path)?
    };
    Some(Mapped {
        page,
        unit,
        page_doc,
        page_file,
        synthetic: FilePosition {
            file_id: synthetic_file,
            offset: TextSize::from(synth_offset as u32),
        },
    })
}

impl Mapped {
    /// 合成单元里的范围 → 页面里的范围。
    ///
    /// 落在前导行（import / 隐式对象）上的位置收敛到页面开头。
    pub fn page_range(&self, range: TextRange) -> TextRange {
        let start = self.page_offset(range.start()).unwrap_or_default();
        let end = self.page_offset(range.end()).unwrap_or(start).max(start);
        TextRange::new(start, end)
    }

    fn page_offset(&self, offset: TextSize) -> Option<TextSize> {
        let (line, col) = jsp::line_col(&self.unit.source, usize::from(offset));
        let (_, file, orig_line, orig_col) = self.unit.to_original(line, col)?;
        if file != self.page {
            return None;
        }
        let offset = jsp::offset_of(&self.page_doc.text, orig_line, orig_col)?;
        Some(TextSize::from(offset as u32))
    }

    /// 结果里的跳转目标落在合成单元上的，改写成页面里的位置。
    pub fn remap_targets(&self, targets: Vec<NavigationTarget>) -> Vec<NavigationTarget> {
        targets
            .into_iter()
            .map(|mut target| {
                match target.file {
                    NavFile::Source(file) if file == self.synthetic.file_id => {}
                    _ => return target,
                }
                target.file = NavFile::Source(self.page_file);
                target.focus_range = self.page_range(target.focus_range);
                target.full_range = self.page_range(target.full_range);
                target
            })
            .collect()
    }
}

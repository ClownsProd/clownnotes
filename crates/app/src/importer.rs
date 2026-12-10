//! Importing into an organization, for any member: a ClownNotes export, an
//! AFFiNE workspace, a zip of markdown files or one markdown file, at the
//! top level or under a page. The server finds out which it is.

use clown_core::*;
use gpui_kit::component::{ActiveTheme as _, StyledExt as _, WindowExt as _, v_flex};
use gpui_kit::*;

use crate::net::{self, Api, PickedFile};

/// What the file picker offers for an import.
pub const FORMATS_HELP: &str = "A ClownNotes export (.zip), an AFFiNE workspace (.affine, or its snapshot .zip), \
     a zip of markdown files from Obsidian, Notion or elsewhere, or a single .md file.";

struct ImportView {
    file: String,
    /// `None` while the file is being sent and read.
    outcome: Option<Result<ImportReport, SharedString>>,
}

impl Render for ImportView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        match &self.outcome {
            None => v_flex()
                .gap_2()
                .child(div().text_sm().child(format!("Sending and reading {}…", self.file)))
                .child(div().text_xs().text_color(muted).child("A large archive can take a while.")),
            Some(Ok(report)) => v_flex().child(report_view(report, cx)),
            Some(Err(error)) => v_flex()
                .gap_2()
                .child(div().text_sm().text_color(cx.theme().danger).child(error.clone()))
                .child(div().text_xs().text_color(muted).child(FORMATS_HELP)),
        }
    }
}

/// What an import brought in, and what it could not bring over as it was.
pub fn report_view(report: &ImportReport, cx: &App) -> AnyElement {
    let muted = cx.theme().muted_foreground;
    let org = report.org.as_ref().map_or(String::new(), |o| format!(" into “{}”", o.name));
    let mut result = v_flex()
        .gap_2()
        .p_3()
        .rounded_lg()
        .border_1()
        .border_color(cx.theme().border)
        .child(div().text_sm().font_medium().child(format!(
            "Imported {} and {}{org}.",
            plural(report.pages, "page"),
            plural(report.files, "file")
        )));
    if !report.warnings.is_empty() {
        result = result.child(div().text_xs().text_color(muted).child("Not everything came over as it was:"));
        for warning in report.warnings.iter().take(30) {
            result = result.child(div().text_xs().text_color(muted).child(format!("• {warning}")));
        }
        if report.warnings.len() > 30 {
            result = result
                .child(div().text_xs().text_color(muted).child(format!("…and {} more.", report.warnings.len() - 30)));
        }
    }
    result.into_any_element()
}

pub fn plural(count: usize, what: &str) -> String {
    if count == 1 { format!("1 {what}") } else { format!("{count} {what}s") }
}

/// Asks for a file and imports it into `org`, under the page `parent` when
/// given. A dialog shows the progress and then what came over; the page
/// tree updates on its own, as the server announces the new pages.
pub fn import_into(api: Api, org: Org, parent: Option<PageMeta>, window: &mut Window, cx: &mut App) {
    let files = net::pick_files(net::Accept::Import, false, cx);
    window
        .spawn(cx, async move |cx| {
            let Some(file) = files.await.into_iter().next() else { return };
            let _ = cx.update(|window, cx| start(api, org, parent, file, window, cx));
        })
        .detach();
}

fn start(api: Api, org: Org, parent: Option<PageMeta>, file: PickedFile, window: &mut Window, cx: &mut App) {
    let shown = format!("{} ({})", file.name, crate::media::format_size(file.size as i64));
    let view = cx.new(|_| ImportView { file: shown, outcome: None });
    let title = match &parent {
        Some(page) => format!("Import under “{}”", page.title),
        None => format!("Import into {}", org.name),
    };
    window.open_dialog(cx, {
        let view = view.clone();
        move |dialog, window, _| {
            dialog.title(title.clone()).width(crate::ui::dialog_width(520., window)).child(view.clone())
        }
    });
    let mut path = format!("/api/orgs/{}/import?file={}", org.id, crate::page::percent_encode(&file.name));
    if let Some(parent) = &parent {
        path.push_str(&format!("&parent={}", parent.id));
    }
    cx.spawn(async move |cx| {
        let outcome = api.upload::<ImportReport>(&path, &file).await;
        let _ = view.update(cx, |view, cx| {
            view.outcome = Some(outcome.map_err(|error| error.to_string().into()));
            cx.notify();
        });
    })
    .detach();
}

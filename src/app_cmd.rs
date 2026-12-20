use dicom_core::DataElement;
use dicom_object::InMemDicomObject;

use crate::dicom::TagElement;

pub trait AppCmd: std::fmt::Debug {
    fn execute(&self, app: &mut crate::app::App);
    fn undo(&self, app: &mut crate::app::App);
}

#[allow(dead_code)]
#[derive(Debug)]
pub struct MacroCmd<Cmd: AppCmd> {
    cmds: Vec<Cmd>,
}

impl<Cmd: AppCmd> MacroCmd<Cmd> {
    pub fn _new(cmds: Vec<Cmd>) -> Self {
        Self { cmds }
    }
}

impl<Cmd: AppCmd> AppCmd for MacroCmd<Cmd> {
    fn execute(&self, app: &mut crate::app::App) {
        for cmd in &self.cmds {
            cmd.execute(app);
        }
    }

    fn undo(&self, app: &mut crate::app::App) {
        for cmd in self.cmds.iter().rev() {
            cmd.undo(app);
        }
    }
}

#[derive(Debug, Clone)]
pub struct TagEditCmd {
    pub filename: String,
    pub old_element: TagElement,
    pub new_element: TagElement,
}

impl TagEditCmd {
    pub fn new(filename: String, old_element: TagElement, new_element: TagElement) -> Self {
        Self {
            filename,
            old_element,
            new_element,
        }
    }

    fn apply(&self, app: &mut crate::app::App, element: DataElement<InMemDicomObject>, helper_text: &str) {
        let tag = element.header().tag;
        let source = crate::dicom::TagSource {
            tag,
            filename: self.filename.as_str().into(),
        };
        if let Some(dataset) = app.dicom_data.dicom_obj_for_source_mut(&source) {
            dataset.put_element(element);
        }
        app.refresh_image_dataset(&self.filename);
        app.dicom_data.recompute_stats_for(tag);
        app.refresh_nodes_for(&source);
        app.modified_files.insert(self.filename.clone());
        app.info(format!("{helper_text} {}", source.tag));
    }
}

impl AppCmd for TagEditCmd {
    fn undo(&self, app: &mut crate::app::App) {
        self.apply(app, self.old_element.clone(), "Undo: reverted");
    }

    fn execute(&self, app: &mut crate::app::App) {
        self.apply(app, self.new_element.clone(), "Update: applied");
    }
}

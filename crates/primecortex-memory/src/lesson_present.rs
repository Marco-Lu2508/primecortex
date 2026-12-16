//! `Lesson` presentation helpers (T44, split out of
//! `lessons_quality` for the file-size cap): demotion check,
//! structured rendering, injectability, display text.

use crate::lessons::Lesson;
use crate::lessons_quality::lesson_is_demoted;

impl Lesson {
    /// Whether this lesson is demoted out of retrieval (see
    /// [`lesson_is_demoted`]).
    #[must_use]
    pub fn is_demoted(&self) -> bool {
        lesson_is_demoted(self)
    }

    /// Compact rendering of this lesson (T44): structured lessons
    /// render `When <situation>: <action> (<why>)`; others render
    /// their stored text verbatim.
    #[must_use]
    pub fn rendered_text(&self) -> String {
        crate::lesson_structure::render_structured(&self.structure, &self.text)
    }

    /// Whether this lesson may be injected at all: candidates
    /// (`injectable == false`) never render; `force` rows exempt.
    #[must_use]
    pub fn is_injectable(&self) -> bool {
        self.force || self.injectable
    }

    /// Presentation text (T44): the structured rendering when the
    /// lesson carries one, else the stored text. Injectors render
    /// this; `text` stays the canonical stored form.
    #[must_use]
    pub fn display_text(&self) -> String {
        self.rendered_text()
    }
}

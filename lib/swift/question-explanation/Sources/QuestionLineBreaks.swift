import Foundation

/// Keeps the line breaks a question's author wrote.
///
/// Markdown reads a single newline inside a paragraph as a soft break, which
/// renders as a space. Question explanations are written one labelled line at a
/// time, so both apps turn soft breaks back into line breaks after parsing.
public enum QuestionLineBreaks {
    /// `parsed` with every soft break replaced by a line break. All other
    /// attributes, including block structure, are kept.
    public static func preserving(_ parsed: AttributedString) -> AttributedString {
        var result = AttributedString()
        for run in parsed.runs {
            guard var intent = run.inlinePresentationIntent, intent.contains(.softBreak) else {
                result.append(AttributedString(parsed[run.range]))
                continue
            }
            intent.remove(.softBreak)
            intent.insert(.lineBreak)
            var lineBreak = AttributedString("\n", attributes: run.attributes)
            lineBreak.inlinePresentationIntent = intent
            result.append(lineBreak)
        }
        return result
    }
}

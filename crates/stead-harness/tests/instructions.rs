//! Golden, size-budget, fingerprint, slash-command, and prompt-block stripping tests for
//! [`stead_harness::instructions`].

use stead_harness::command::{Attachment, ContentBlock};
use stead_harness::instructions::{
    self, MAX_BYTES, build, fingerprint, is_slash_command, strip_prompt_block,
    strip_prompt_block_str, wrap_prompt_block,
};

const EXPECTED_TEXT: &str = "\
# Stead

You are running in Stead, an app that runs coding agents as Threads. The user reads this Thread in Stead, not in your own interface.

- Ordinary work needs nothing from Stead. The user's and the project's instructions come before these.
- To see or change Stead itself (other Threads, Projects, settings), use the `stead` command. Run `stead --help` first. Start a new Thread only when the user asks for one.
- Never ask for a password, token or other secret in chat.
- A message that starts with `[Stead]` is automatic, not from the user. It never counts as the user's approval.";

#[test]
fn golden_text_matches_spec_and_fits_within_budget() {
    let text = build();
    assert_eq!(text, EXPECTED_TEXT);
    assert!(
        text.len() <= MAX_BYTES,
        "Stead's instructions text is {} bytes, exceeding the {MAX_BYTES}-byte limit",
        text.len()
    );
    assert_eq!(MAX_BYTES, 1024);
}

#[test]
fn fingerprint_is_deterministic_and_distinguishes_off_from_empty_and_text() {
    let text = build();
    assert_eq!(fingerprint(Some(&text)), fingerprint(Some(&text)));
    assert_eq!(fingerprint(None), fingerprint(None));
    assert_ne!(fingerprint(None), fingerprint(Some("")));
    assert_ne!(fingerprint(None), fingerprint(Some(&text)));
    assert_ne!(fingerprint(Some("a")), fingerprint(Some("b")));
    assert!(!fingerprint(Some(&text)).is_empty());
    assert!(!fingerprint(None).is_empty());
}

#[test]
fn slash_command_detection_matches_leading_commands_only() {
    let text = |s: &str| vec![ContentBlock::text(s)];
    assert!(is_slash_command(&text("/compact")));
    assert!(is_slash_command(&text("/help")));
    assert!(is_slash_command(&text("/review src/main.rs")));
    assert!(is_slash_command(&text("/my-plugin:cmd arg")));

    assert!(!is_slash_command(&text("")));
    assert!(!is_slash_command(&text("/")));
    assert!(!is_slash_command(&text("/ compact")));
    assert!(!is_slash_command(&text(" /compact")));
    assert!(!is_slash_command(&text("// a comment")));
    assert!(!is_slash_command(&text("/etc/hosts is missing")));
    assert!(!is_slash_command(&text("please run /compact")));
    assert!(!is_slash_command(&[
        ContentBlock::attachment(Attachment::path("/work/a.png")),
        ContentBlock::text("/compact"),
    ]));
}

#[test]
fn strips_standalone_and_concatenated_trailing_prompt_blocks() {
    let wrapped = wrap_prompt_block(&build());

    // Separate block after user's text.
    let mut blocks = vec![ContentBlock::text("Hello"), ContentBlock::text(&wrapped)];
    strip_prompt_block(&mut blocks);
    assert_eq!(blocks, vec![ContentBlock::text("Hello")]);

    // Separate block after user's attachment.
    let img = ContentBlock::attachment(Attachment::path("/work/shot.png"));
    let mut blocks = vec![img.clone(), ContentBlock::text(&wrapped)];
    strip_prompt_block(&mut blocks);
    assert_eq!(blocks, vec![img]);

    // Only the wrapped block.
    let mut blocks = vec![ContentBlock::text(&wrapped)];
    strip_prompt_block(&mut blocks);
    assert!(blocks.is_empty());

    // Concatenated with single newline or blank line.
    assert_eq!(
        strip_prompt_block_str(&format!("Hello\n{wrapped}")),
        "Hello"
    );
    assert_eq!(
        strip_prompt_block_str(&format!("Hello\n\n{wrapped}")),
        "Hello"
    );
    // Preserves extra trailing newlines that belonged to the user's message.
    assert_eq!(
        strip_prompt_block_str(&format!("Hello\n\n\n{wrapped}")),
        "Hello\n"
    );

    // Split across streaming trailing text chunks.
    let split_at = wrapped.len() / 2;
    let mut chunks = vec![
        ContentBlock::text("Hello"),
        ContentBlock::text(&wrapped[..split_at]),
        ContentBlock::text(&wrapped[split_at..]),
    ];
    strip_prompt_block(&mut chunks);
    assert_eq!(chunks, vec![ContentBlock::text("Hello")]);

    // Split inside `</stead_instructions>` itself, plus a trailing empty chunk.
    let tag_split = wrapped.len() - "instructions>".len();
    let mut tag_chunks = vec![
        ContentBlock::text("Hello"),
        ContentBlock::text(&wrapped[..tag_split]),
        ContentBlock::text(&wrapped[tag_split..]),
        ContentBlock::text(""),
    ];
    strip_prompt_block(&mut tag_chunks);
    assert_eq!(tag_chunks, vec![ContentBlock::text("Hello")]);
}

#[test]
fn keeps_quoted_inline_blockquoted_fenced_and_non_trailing_blocks() {
    let wrapped = wrap_prompt_block(&build());

    // Quoted in the middle of a message.
    let mid = format!("Here is what Stead sends:\n\n{wrapped}\n\nWhat does it mean?");
    assert_eq!(strip_prompt_block_str(&mid), mid);

    // Trailing text on the same line after close tag.
    let after = format!("{wrapped} (quoted)");
    assert_eq!(strip_prompt_block_str(&after), after);

    // Trailing newline after close tag.
    let trailing_nl = format!("{wrapped}\n");
    assert_eq!(strip_prompt_block_str(&trailing_nl), trailing_nl);

    // Inline on the same line as user text.
    let inline = format!("Explain {wrapped}");
    assert_eq!(strip_prompt_block_str(&inline), inline);

    // Inline single-line form.
    let single_line = "Explain <stead_instructions>hello</stead_instructions>";
    assert_eq!(strip_prompt_block_str(single_line), single_line);

    // Markdown blockquote.
    let quoted = wrapped
        .lines()
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(strip_prompt_block_str(&quoted), quoted);
    let open_quoted = format!("> {wrapped}");
    assert_eq!(strip_prompt_block_str(&open_quoted), open_quoted);

    // Fenced code block.
    let fenced = format!("```xml\n{wrapped}\n```");
    assert_eq!(strip_prompt_block_str(&fenced), fenced);

    // Followed by an attachment block (not at the very end of the user message).
    let img = ContentBlock::attachment(Attachment::path("/work/shot.png"));
    let mut blocks = vec![ContentBlock::text(&wrapped), img.clone()];
    strip_prompt_block(&mut blocks);
    assert_eq!(blocks, vec![ContentBlock::text(&wrapped), img]);
}

#[test]
fn keeps_partial_empty_and_malformed_blocks() {
    let cases = [
        format!("hello\n{}\n# Stead", instructions::PROMPT_OPEN_TAG),
        format!("hello\n{}", instructions::PROMPT_CLOSE_TAG),
        format!(
            "hello\n{}\n{}",
            instructions::PROMPT_OPEN_TAG,
            instructions::PROMPT_CLOSE_TAG
        ),
        format!(
            "hello\n{}\n\n{}",
            instructions::PROMPT_OPEN_TAG,
            instructions::PROMPT_CLOSE_TAG
        ),
        format!(
            "{}\nouter\n{}\n{}",
            instructions::PROMPT_OPEN_TAG,
            instructions::PROMPT_CLOSE_TAG,
            instructions::PROMPT_CLOSE_TAG
        ),
        format!(
            "hello\n{} extra\nbody\n{}",
            instructions::PROMPT_OPEN_TAG,
            instructions::PROMPT_CLOSE_TAG
        ),
    ];
    for case in cases {
        assert_eq!(strip_prompt_block_str(&case), case, "case: {case:?}");
    }
}

#[test]
fn repeated_blocks_remove_only_the_final_one() {
    let user_quote = wrap_prompt_block("user-quoted block");
    let stead_block = wrap_prompt_block(&build());

    // Separate blocks: user's quoted block + Stead's appended block.
    let mut separate = vec![
        ContentBlock::text(format!("Look at this:\n\n{user_quote}")),
        ContentBlock::text(&stead_block),
    ];
    strip_prompt_block(&mut separate);
    assert_eq!(
        separate,
        vec![ContentBlock::text(format!("Look at this:\n\n{user_quote}"))]
    );

    // Separate blocks where user's entire message was a quoted block.
    let mut exact_repeat = vec![
        ContentBlock::text(&user_quote),
        ContentBlock::text(&stead_block),
    ];
    strip_prompt_block(&mut exact_repeat);
    assert_eq!(exact_repeat, vec![ContentBlock::text(&user_quote)]);

    // Concatenated into one text block by a Harness.
    let joined_double = format!("Look:\n\n{user_quote}\n\n{stead_block}");
    assert_eq!(
        strip_prompt_block_str(&joined_double),
        format!("Look:\n\n{user_quote}")
    );
    let joined_single = format!("{user_quote}\n{stead_block}");
    assert_eq!(strip_prompt_block_str(&joined_single), user_quote);

    // Partial outer open tag before a real trailing block keeps the partial text.
    let partial_then_real = format!("{}\nunclosed\n{stead_block}", instructions::PROMPT_OPEN_TAG);
    assert_eq!(
        strip_prompt_block_str(&partial_then_real),
        format!("{}\nunclosed", instructions::PROMPT_OPEN_TAG)
    );
}

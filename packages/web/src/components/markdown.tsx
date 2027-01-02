import {
	type ComponentProps,
	isValidElement,
	memo,
	type ReactNode,
	useEffect,
	useMemo,
	useState,
} from "react";
import ReactMarkdown, { type Components } from "react-markdown";
import remarkGfm from "remark-gfm";

type Highlight = typeof import("./highlight.ts").highlight;

let loadedHighlight: Highlight | undefined;

/** The highlighter, fetched when the first code block with a language shows. */
function useHighlight(wanted: boolean): Highlight | undefined {
	const [highlight, setHighlight] = useState(() => loadedHighlight);
	useEffect(() => {
		if (!wanted || highlight !== undefined) {
			return;
		}
		let stale = false;
		import("./highlight.ts").then(
			(module) => {
				loadedHighlight = module.highlight;
				if (!stale) {
					setHighlight(() => module.highlight);
				}
			},
			// Offline, or the app was upgraded under the page: the code stays plain.
			() => {},
		);
		return () => {
			stale = true;
		};
	}, [wanted, highlight]);
	return highlight;
}

/** A fenced or indented code block, which `react-markdown` hands over as `<pre><code>`. */
function CodeBlock({ children }: ComponentProps<"pre">) {
	const code = isValidElement<{ className?: string; children?: ReactNode }>(
		children,
	)
		? children.props
		: undefined;
	const language = /language-(\S+)/.exec(code?.className ?? "")?.[1];
	const text = String(code?.children ?? "").replace(/\n$/, "");
	const highlight = useHighlight(language !== undefined);
	const marked = useMemo(
		() => (language === undefined ? undefined : highlight?.(text, language)),
		[highlight, text, language],
	);
	return (
		<pre>
			<code className={code?.className}>{marked ?? text}</code>
		</pre>
	);
}

const PLUGINS = [remarkGfm];

const COMPONENTS: Components = {
	pre: ({ node: _, ...props }) => <CodeBlock {...props} />,
	// A footnote's link stays in the page; any other opens apart from the app.
	a: ({ node: _, ...props }) =>
		props.href?.startsWith("#") ? (
			<a {...props} />
		) : (
			<a {...props} target="_blank" rel="noreferrer" />
		),
	// Steady's Content Security Policy refuses images from elsewhere, so link to them.
	img: ({ src, alt }) => (
		<a
			href={typeof src === "string" ? src : undefined}
			target="_blank"
			rel="noreferrer"
		>
			{alt || "Image"}
		</a>
	),
	table: ({ node: _, ...props }) => (
		<div className="overflow-x-auto">
			<table {...props} />
		</div>
	),
};

/** GitHub-flavoured Markdown. Raw HTML in it is shown as text. */
export const Markdown = memo(function Markdown({
	text,
}: {
	readonly text: string;
}) {
	return (
		<div className="markdown min-w-0 break-words text-sm">
			<ReactMarkdown remarkPlugins={PLUGINS} components={COMPONENTS}>
				{text}
			</ReactMarkdown>
		</div>
	);
});

/**
 * Code highlighting. The grammars are large, so this module is only ever imported with
 * `import()`, which `build.ts` splits into a chunk of its own.
 */
import { common, createLowlight } from "lowlight";
import { createElement, type ReactNode } from "react";

const lowlight = createLowlight(common);

type Nodes = ReturnType<typeof lowlight.highlight>["children"];

function toReact(nodes: Nodes): ReactNode[] {
	return nodes.map((node, index) => {
		if (node.type === "text") {
			return node.value;
		}
		if (node.type !== "element") {
			return null;
		}
		const { className } = node.properties;
		return createElement(
			"span",
			{
				// A highlighted block is replaced whole, so positions are stable enough for keys.
				key: index,
				className: Array.isArray(className) ? className.join(" ") : undefined,
			},
			...toReact(node.children as Nodes),
		);
	});
}

/** `code` with its tokens marked, or `undefined` for a language without a grammar here. */
export function highlight(
	code: string,
	language: string,
): ReactNode[] | undefined {
	return lowlight.registered(language)
		? toReact(lowlight.highlight(language, code).children)
		: undefined;
}

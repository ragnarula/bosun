import {
  isValidElement,
  lazy,
  Suspense,
  type ComponentProps,
  type ReactNode,
} from "react";
import ReactMarkdown, { type Components } from "react-markdown";
import remarkGfm from "remark-gfm";
import styles from "./Markdown.module.css";
import { safeUrl } from "./safeUrl";

// mermaid is large, so its chunk loads only when a diagram is drawn.
const Mermaid = lazy(() => import("./Mermaid"));

/** Text an agent wrote, drawn as Markdown. Raw HTML is dropped, links follow
 * only `safeUrl`, and images show their text: an image an agent names would
 * load from any server it chose. `live` text is still arriving, so a mermaid
 * fence in it shows its source until it is complete. */
export function Markdown({
  text,
  live = false,
}: {
  text: string;
  live?: boolean;
}) {
  return (
    <div className={styles.markdown}>
      <ReactMarkdown
        remarkPlugins={[remarkGfm]}
        skipHtml
        urlTransform={safeUrl}
        components={live ? LIVE_COMPONENTS : COMPONENTS}
      >
        {text}
      </ReactMarkdown>
    </div>
  );
}

function Link({ href, children }: ComponentProps<"a">) {
  if (href === undefined) return <span>{children}</span>;
  return (
    <a href={href} target="_blank" rel="noopener noreferrer">
      {children}
    </a>
  );
}

function Image({ alt }: ComponentProps<"img">) {
  return alt ? <span>{alt}</span> : null;
}

/** The source of a ```mermaid fence, which `pre` holds as one `code`. */
function mermaidSource(children: ReactNode): string | undefined {
  if (!isValidElement<{ className?: string; children?: ReactNode }>(children)) {
    return undefined;
  }
  const { className, children: code } = children.props;
  if (className !== "language-mermaid" || typeof code !== "string") {
    return undefined;
  }
  return code;
}

function CodeBlock({ children }: ComponentProps<"pre">) {
  return <pre className={styles.pre}>{children}</pre>;
}

function DiagramOrCode({ children }: ComponentProps<"pre">) {
  const source = mermaidSource(children);
  if (source === undefined) return <CodeBlock>{children}</CodeBlock>;
  const fallback = <CodeBlock>{source}</CodeBlock>;
  return (
    <Suspense fallback={fallback}>
      <Mermaid key={source} source={source} fallback={fallback} />
    </Suspense>
  );
}

const LIVE_COMPONENTS: Components = { a: Link, img: Image, pre: CodeBlock };
const COMPONENTS: Components = { ...LIVE_COMPONENTS, pre: DiagramOrCode };

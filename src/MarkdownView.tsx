import React from "react";
import ReactMarkdown, { type Components } from "react-markdown";
import remarkGfm from "remark-gfm";

export function normalizeLocalPathKey(raw: string): string {
  let s = raw.trim().replace(/^[<"'`]+|[>"'`]+$/g, "");
  if (!s) return "";
  if (/^https?:\/\//i.test(s)) return "";
  if (/^file:\/\//i.test(s)) {
    s = s.replace(/^file:\/\/(?:localhost)?/i, "");
    const qIdx = s.search(/[?#]/);
    if (qIdx >= 0) s = s.slice(0, qIdx);
    try {
      s = decodeURIComponent(s);
    } catch {
      // Keep raw string if percent-encoding is malformed
    }
    if (/^\/[a-zA-Z]:/.test(s)) {
      s = s.slice(1);
    }
  } else {
    const hashIdx = s.indexOf("#");
    if (hashIdx >= 0) s = s.slice(0, hashIdx);
  }
  if (s.startsWith("\\\\?\\")) {
    s = s.slice(4);
  }
  return s.replace(/\\/g, "/").toLowerCase();
}

/**
 * Strictly sanitize URLs so javascript:/data:/vbscript: links can never execute.
 * Only http:, https:, mailto:, and fragment (#) links remain clickable.
 */
function safeUrlTransform(url: string): string {
  const trimmed = (url || "").trim();
  if (!trimmed) return "";
  if (trimmed.startsWith("#")) return trimmed;
  if (/^(https?:|mailto:)/i.test(trimmed)) return trimmed;
  // Preserve file:// or local paths only as sentinel so img/a components can inspect & handle safely
  if (/^file:\/\//i.test(trimmed) || /^[a-zA-Z]:[\\/]/.test(trimmed)) {
    return trimmed;
  }
  return "";
}

interface MarkdownViewProps {
  content: string;
  hiddenImageKeys?: Set<string>;
  compact?: boolean;
}

export const MarkdownView = React.memo(function MarkdownView({
  content,
  hiddenImageKeys,
  compact = false,
}: MarkdownViewProps) {
  const components: Components = {
    a: ({ href, children }) => {
      const safeHref = (href || "").trim();
      const isWebLink = /^(https?:|mailto:)/i.test(safeHref);
      if (!isWebLink) {
        // Render local file:// references as clean code-like path chips instead of broken/unsafe links
        return (
          <span className="ag-md-local-ref" title={safeHref || undefined}>
            {children}
          </span>
        );
      }
      return (
        <a
          href={safeHref}
          target="_blank"
          rel="noopener noreferrer"
          className="ag-md-link"
        >
          {children}
        </a>
      );
    },
    img: ({ src, alt }) => {
      const rawSrc = (src || "").trim();
      if (!rawSrc) return null;
      if (hiddenImageKeys && hiddenImageKeys.size > 0) {
        const key = normalizeLocalPathKey(rawSrc);
        if (key && hiddenImageKeys.has(key)) {
          // Already displayed as a message attachment thumbnail — do not duplicate inline
          return null;
        }
      }
      // Only render safe http(s) remote images inline; local paths not in attachments fall back to alt text
      if (!/^https?:\/\//i.test(rawSrc)) {
        return alt ? <span className="ag-md-local-ref">[{alt}]</span> : null;
      }
      return (
        <img
          src={rawSrc}
          alt={alt || ""}
          className="ag-md-img"
          loading="lazy"
        />
      );
    },
    table: ({ children }) => (
      <div className="ag-md-table-wrap">
        <table className="ag-md-table">{children}</table>
      </div>
    ),
    pre: ({ children }) => <pre className="ag-md-pre">{children}</pre>,
    code: ({ className, children, ...rest }) => {
      const isBlock = Boolean(className && className.includes("language-"));
      return (
        <code
          className={isBlock ? `ag-md-code-block ${className}` : "ag-md-code-inline"}
          {...rest}
        >
          {children}
        </code>
      );
    },
  };

  return (
    <div className={`ag-md ${compact ? "ag-md-compact" : ""}`}>
      <ReactMarkdown
        remarkPlugins={[remarkGfm]}
        urlTransform={safeUrlTransform}
        components={components}
      >
        {content}
      </ReactMarkdown>
    </div>
  );
}, (prev, next) => {
  if (prev.content !== next.content || prev.compact !== next.compact) return false;
  const a = prev.hiddenImageKeys;
  const b = next.hiddenImageKeys;
  if (a === b) return true;
  if (!a || !b || a.size !== b.size) return false;
  for (const key of a) if (!b.has(key)) return false;
  return true;
});

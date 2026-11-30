import { Link } from "react-router";

/** The in-app route of one tracker item. The key rides a query parameter
 * and stays opaque (the work table's decision). */
export function workItemPath(itemKey: string): string {
  return `/work/item?key=${encodeURIComponent(itemKey)}`;
}

export interface WorkItemLinkProps {
  itemKey:  string;
  /** The link's own text and hover classes; the caller matches its row. */
  className: string;
}

/** A provider-stable work-item key (`owner/repo#123`) as a link to the
 * tracker item — the one place the app formats that route. */
export function WorkItemLink({ itemKey, className }: WorkItemLinkProps) {
  return (
    <Link to={workItemPath(itemKey)} className={className}>
      {itemKey}
    </Link>
  );
}

import { renderTable } from "@app/lib/table";
import "./report-table.css";

// Used only by the /reports component, so the code-splitter carries it,
// and its stylesheet, into the route's lazy chunk.
export function ReportTable({ rows }: { rows: [string, number][] }) {
  return <pre className="report-table">{renderTable(rows)}</pre>;
}

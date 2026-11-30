// A module of side effects alone: its stylesheet. Button (about, index) and
// Panel (index, notes) import it, so its chunk is reached from all three
// route chunks and from no other module's set: a chunk of its own holding
// no JS, a pure CSS chunk, which the build drops; the chunks that import
// it take over its sheet and the file its sheet names by url(), which
// their manifest rows then list.
import "./accent.css";

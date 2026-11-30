// `?raw` of a text file of a non-web language, of a TSX source and of a
// file under public/.
import infra from "../infra/main.tf?raw";
import badgeSource from "../components/Badge.tsx?raw";
import notice from "/notice.txt?raw";

export const rawTexts = { infra, badgeSource, notice };

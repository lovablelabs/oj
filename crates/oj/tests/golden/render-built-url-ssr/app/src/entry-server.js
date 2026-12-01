import big from "./big.png";
import note from "./note.txt?url";
import pub from "/pub.png";

export function render() {
  return `<img src="${big}"><a href="${note}">note</a><img src="${pub}">`;
}

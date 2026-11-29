import frame from "./frame.html?url";
import sprite from "./sprite.svg?url";

const iframe = document.createElement("iframe");
iframe.src = frame;
document.body.append(iframe);
console.log(sprite);

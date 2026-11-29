import a from "./big.png?v=1";
import b from "./small.svg?no-inline&foo=bar";
import c from "./big.png?url&x=1";
import d from "/pub.png?foo=1";
import e from "./big.png?inline&v=2";
import f from "./small.svg?url";
import g from "./small.svg";
console.log(a, b, c, d, e.length, f, g);

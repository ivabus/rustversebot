#import "prelude.typ": conf, verbatim_digits
#show: conf.with(mode: "shiyu", size: "small")

#align(center)[
  #image("images/shiyu.webp", width: 30%)
]

#let format_rating(r) = {
  if r == "" [—]
  else if r == "B" { text(fill: blue.lighten(50%))[B] }
  else if r == "A" { text(fill: purple.lighten(50%))[A] }
  else if r == "S" { text(fill: orange.lighten(50%))[S] }
  else if r == "S+" { text(fill: blue.lighten(50%))[S+] }
  else [#r]
}

#let input = json("input.json");
#for (n, player) in input.top.enumerate() {
  rect(stroke: white, width: 100%, inset: 10pt, radius: 10pt)[
    #pad(right: 85pt)[#(n + 1). #verbatim_digits[#player.nickname]]
    #place(right + horizon)[#player.score]
    #place(center + horizon, dx: 48pt)[
      #format_rating(player.rating)
    ]
  ]
}

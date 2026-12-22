#import "prelude.typ": conf, verbatim_digits
#show: conf.with(mode: "da", size: "small")

#align(center)[
  #image("images/da.webp", width: 50%)
]

#let input = json("input.json");
#for (n, player) in input.top.enumerate() {
  rect(stroke: white, width: 100%, inset: 10pt, radius: 10pt)[
    #pad(right: if player.hard_score != 0 { 125pt } else { 85pt })[#(n + 1). #verbatim_digits[#player.nickname]]
    #place(right + horizon)[#player.total_score]
    #place(right + horizon, dx: -64pt)[#(player.stars + player.at("hard_stars", default: 0)) x]
    #place(right + horizon, dx: -45pt)[#image("images/star-icon.png")]

    #if player.hard_score != 0 {
      place(right + top, dx: -95pt, dy: -2.5pt)[#text(size: 6pt)[#player.normal_score]]
      place(right + bottom, dx: -95pt, dy: 2.5pt)[#text(size: 6pt)[#player.hard_score]]
    }

  ]
}

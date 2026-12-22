#import "prelude.typ": conf, season_dates, affinities

#let album = sys.inputs.at("album", default: "false") == "true"
#show: conf.with(mode: "shiyu", size: "small", numbered: album)

#let input = json("input.json");

// Apply the original edge fades to the visible crop, not to the source bitmap.
#let portrait(file, width, height) = {
  let uri = read("images/" + file)
  let svg = "<svg xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink'
      width='" + str(width.pt()) + "' height='" + str(height.pt()) + "'>
    <defs>
      <linearGradient id='fade'>
        <stop offset='0%' stop-color='white' stop-opacity='0'/>
        <stop offset='22%' stop-color='white'/>
        <stop offset='90%' stop-color='white'/>
        <stop offset='100%' stop-color='white' stop-opacity='0'/>
      </linearGradient>
      <mask id='art' maskUnits='userSpaceOnUse' x='0' y='0' width='100%' height='100%'>
        <rect width='100%' height='100%' fill='url(#fade)'/>
      </mask>
    </defs>
    <g mask='url(#art)' opacity='.82'>
      <image width='100%' height='100%'
        preserveAspectRatio='xMidYMid slice' xlink:href='" + uri + "'/>
    </g>
  </svg>"
  image(bytes(svg), format: "svg", width: width, height: height)
}

#let with-portrait(monster, body) = {
  let file = input.at("portraits", default: (:)).at(monster.at("image", default: ""), default: none)
  if file == none { return body }
  layout(size => {
    // Inside the frame, the text determines the height and starts at the top.
    let edge = 14.5pt // 15pt inset minus half the stroke
    let w = (size.width + 2 * edge) * 30%
    let details = block(width: size.width + edge - w - 5pt, breakable: false, body)
    let h = measure(details).height + 2 * edge
    place(top + right, dx: edge, dy: -edge, block(
      width: w, height: h, clip: true,
      portrait(file, w, h),
    ))
    details
  })
}

#let header = align(center)[
  #image("images/shiyu.webp", width: 25%)
  #input.name, id: #input.id\
  #season_dates(input)
]

#let rooms = input.zone.values().filter(
  room => room.layer_room.len() > 0
).sorted(key: room => (room.at("child_order", default: 999), room.name))
// Reserve up to six photos for Deadly Assault in a paired album.
#let per-page = calc.max(1, calc.ceil(rooms.len() / 4))
#header
#for (k, room) in rooms.enumerate() {
  if album and k > 0 and calc.rem(k, per-page) == 0 {
    pagebreak()
    header
  }
  rect(width: 100%, radius: 10pt)[
    #set text(size: 8pt)
    #text(size: 11pt, baseline: 2pt)[#room.name]
    #let monsters = (
      room
        .layer_room
        .values()
        .first()
        .monster_list
        .values()
        .sorted(key: x => x.stats.at("hp"))
        .rev()
    )
    #if monsters.len() > 0 [
      #affinities(monsters.first().element)
    ]

    // Nanoka repeats the universal scoring rules under this ID in every room.
    #for (_, buff) in room.layer_buff.pairs().filter(p => p.first() != "62001001" and p.last().desc.len() != 0) [
      #let lines = buff.desc.replace("\n", "").replace("·", "\n·").trim()
      #lines\
    ]

    #grid(columns: (1fr,), inset: 4pt, ..monsters.map(monster => [
          #rect(width: 100%)[
            #with-portrait(monster)[
              #monster.name.replace("_", "_\u{200b}")\
              #let stats = monster.stats
              #affinities(monster.element)

              HP: #int(calc.round(stats.at("hp")))\
              ATK: #int(calc.round(stats.at("attack")))\
              DEF: #int(calc.round(stats.at("defence")))\
            ]
          ]
        ]))
  ]
}

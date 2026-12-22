#import "prelude.typ": conf, verbatim_digits

#show: conf.with(mode: "shiyu", size: "medium")

#let input = json("input.json");

// season info for boss names
#let season = json("season.json");


#align(center)[
  #verbatim_digits[#input.nick_name]
  #grid(
    columns: 1,
    align: (center),
    inset: 3pt,
    [#input.brief.score],
    [#input.brief.rating],
    [#(input.brief.rank_percent / 100)%],
  )
]

#let room_view(room, is_hard: false) = [
  #rect(width: 100%, radius: 16pt, stroke: if is_hard { red } else { white })[
    #place(right + top)[#room.score]

    #set text(size: 9pt)

    #let zone = season.zone.at(str(room.layer_id), default: none)
    #let room_data = if zone != none and zone.layer_room.len() > 0 {
      zone.layer_room.at(str(room.layer_id), default: zone.layer_room.values().first())
    } else {
      none
    }
    #(
      if room_data != none and room_data.monster_list.len() > 0 {
        room_data
          .monster_list
          .values()
          .sorted(key: a => a.stats.at("hp"))
          .last()
          .name
      } else if zone != none and zone.at("name", default: "") != "" {
        zone.name
      } else {
        "—"
      }
    )

    #columns(3)[
      #for avatar in room.avatar_list [
        #align(center + horizon)[
          #box(
            width: 50pt,
            height: 50pt,
            radius: 50%,
            clip: true,
            stroke: 1pt + white,
            image(
              "images/" + avatar.role_square_url.split("/").last(),
              width: 50pt,
            ),
          )
          #if avatar.rank != 0 and avatar.rarity != "A" [
            #place(center + top, dx: 25pt)[
              #avatar.rank
            ]
          ]
        ]
        #colbreak()
      ]
    ]
  ]

]

#for room in input.fitfh_layer_detail.layer_challenge_info_list [
  #room_view(room)
]

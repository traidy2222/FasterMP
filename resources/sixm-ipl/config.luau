-- Set remove = false to leave an IPL in its normal game state.
-- Keep hashes as strings. The order is used by the IPL console commands.
IPLConfig = {
    placements = {
        { hash = "0EB3D3675309BAAA", remove = true },
        { hash = "3DCAF3062F32BE51", remove = true },
        { hash = "3FE9055C262684E0", remove = true },
        { hash = "4ECE1A6C7D0E2CA3", remove = true },
        { hash = "57BF2809B9AC3204", remove = true },
        { hash = "6413162A32AE322D", remove = true },
        { hash = "6F532A92B61254E9", remove = true },
        { hash = "741DFCCBCA4877AD", remove = true },
        { hash = "786F74F7093824E3", remove = true },
        { hash = "7967CA033FC37D64", remove = true },
        { hash = "D6DB29284D5742D2", remove = true },
        { hash = "DCF8F998364AC4B7", remove = true }, -- San 4 San Sound Studio boards
        { hash = "E14326E1B2167458", remove = true },
    },

    -- Door IDs come from doorprobe. true locks; false forces unlocked.
    doors = {
        -- ["6812AB5A722AB8AD"] = true,
    },

    -- Up to 100 map pins. Copy coordinates from the place to mark.
    map_marks = {
        -- { x = 100, y = 200, z = 30, kind = "place", label = "Workshop" },
    },
}

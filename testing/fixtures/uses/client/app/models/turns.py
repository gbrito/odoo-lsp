"""Names that are bound on one way through the code and not on another. What is asked is `carrier`
of a parcel; a line has one of its own."""


class Base(models.AbstractModel):
    _inherit = "base"

    def of_any_model(self):
        self.carrier  # carrier:possible
        return self.sudo()


def not_of_base(env):
    env["x.parcel.line"].sudo().carrier  # carrier:elsewhere
    env["x.parcel"].sudo().carrier  # carrier:use


def left_the_loop(env, things):
    rec = env["x.parcel.line"].search([])
    for thing in things:
        if thing.ok:
            rec = env["x.parcel"].browse(thing.id)
            break
        rec.carrier  # carrier:possible
    rec.carrier  # carrier:possible
    found = None
    for thing in things:
        if thing.ok:
            found = env["x.parcel"].browse(thing.id)
            continue
        found.carrier  # carrier:use
    found.carrier  # carrier:use


def round_after_round(env, things):
    rec = env["x.parcel.line"].search([])
    while rec.carrier:  # carrier:possible
        rec.carrier  # carrier:possible
        rec = rec.parcel_id
        rec.carrier  # carrier:possible
    last = line = env["x.parcel.line"]
    for line in things.line_ids or line:
        last.carrier  # carrier:elsewhere
        last = last.browse(1)


def one_or_the_other(env, convert, flag):
    (convert(flag) or env["x.parcel"]).carrier  # carrier:possible
    (flag and env["x.parcel"]).carrier  # carrier:use
    (env["x.parcel"] if flag else convert(flag)).carrier  # carrier:possible
    (env["x.parcel"] if flag else None).carrier  # carrier:use
    rec = convert(flag) or env["x.parcel.line"]
    rec.sudo().carrier  # carrier:possible
    rec.filtered("carrier").carrier  # carrier:possible
    for each in rec:
        each.carrier  # carrier:possible
    for each in [env["x.parcel.line"], env["x.parcel"]]:
        each.carrier  # carrier:possible


def given(env, rec, other=None):
    if not rec:
        rec = env["x.parcel"].browse(1)
    rec.carrier  # carrier:possible
    other = other or env["x.parcel.line"]
    other.carrier  # carrier:possible


def both_ways(env, flag):
    rec = env["x.parcel.line"].browse(1)
    if flag == 1:
        rec = rec.parcel_id
    elif flag == 2:
        return rec.carrier  # carrier:elsewhere
    else:
        rec = rec.parcel_id
    rec.carrier  # carrier:use
    if flag == 3:
        rec = env["x.parcel.line"]
        if flag:
            return
        else:
            raise ValueError
    rec.carrier  # carrier:use
    if flag == 4:
        rec = env["x.parcel.line"]
        if flag:
            return
    rec.carrier  # carrier:possible


def tried(env, flag):
    line = env["x.parcel.line"].browse(1)
    rec = line
    try:
        rec = line.parcel_id
        rec.carrier  # carrier:use
    except KeyError:
        rec.carrier  # carrier:possible
        return
    else:
        rec.carrier  # carrier:use
    finally:
        rec.carrier  # carrier:possible
    rec.carrier  # carrier:use
    try:
        rec = line
    except KeyError:
        pass
    rec.carrier  # carrier:possible


def matched(env, flag):
    rec = other = env["x.parcel.line"].browse(1)
    match flag:
        case 1:
            other = env["x.parcel"]
        case [rec, *_]:
            rec.carrier, other.carrier  # carrier:possible carrier:elsewhere
    rec.carrier, other.carrier  # carrier:possible

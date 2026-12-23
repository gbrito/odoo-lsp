"""Names that stand for something else later on, or only in one case. What is asked is `carrier` of
a parcel; a line has one of its own."""


def rebound(env, convert, flag):
    rec = env["x.parcel"].search([])
    rec.carrier  # carrier:use
    rec = convert(rec, rec.carrier)  # carrier:use
    rec.carrier  # carrier:possible
    rec = env["x.parcel.line"].browse(1)
    rec.carrier  # carrier:elsewhere
    line = rec
    line = line.parcel_id
    line.carrier  # carrier:use
    first, *rest = convert(line), line.carrier  # carrier:use
    first.carrier, rest.carrier  # carrier:possible
    line, rec = rec, line
    line.carrier, rec.carrier  # carrier:elsewhere carrier:use


def branches(env, convert, flag):
    rec = env["x.parcel"].search([])
    if flag:
        rec = env["x.parcel.line"].search([])
        rec.carrier  # carrier:elsewhere
    else:
        rec.carrier  # carrier:use
    rec.carrier  # carrier:possible
    rec.sudo().carrier  # carrier:possible

    known = None
    if flag:
        known = env["x.parcel"].search([])
    known.carrier  # carrier:use
    if not known:
        known = env["x.parcel"].create({})
    known.carrier  # carrier:use
    if flag == 2:
        known = convert(known)
        return known.carrier  # carrier:possible
    known.carrier  # carrier:use
    try:
        known.carrier  # carrier:use
    except ValueError:
        known = convert(known)
    known.carrier  # carrier:possible


def loops(env, convert, things):
    rec = env["x.parcel"].search([])
    for line in rec.line_ids:
        line.carrier  # carrier:elsewhere
    for rec in things:
        rec.carrier  # carrier:possible
    rec.carrier  # carrier:possible
    with convert(rec) as rec:
        rec.carrier  # carrier:possible


def within(env, convert):
    rec = env["x.parcel"].search([])

    def inner(rec, *others, other=rec):
        return rec.carrier, other.carrier  # carrier:possible carrier:use

    def around():
        return rec.carrier  # carrier:use

    convert(lambda rec: rec.carrier)  # carrier:possible
    rec.line_ids.filtered(lambda rec: rec.carrier)  # carrier:elsewhere
    rec.filtered(lambda rec: rec.line_ids.filtered(lambda line: line.carrier))  # carrier:elsewhere
    rec.line_ids.sorted(key=lambda line: line.parcel_id.carrier)  # carrier:use
    [rec.carrier for rec in convert(rec)]  # carrier:possible
    [line.carrier for one in rec for line in one.line_ids]  # carrier:elsewhere
    [rec.carrier for rec in rec.line_ids if rec.carrier]  # carrier:elsewhere carrier:elsewhere
    return rec.carrier, inner, around  # carrier:use

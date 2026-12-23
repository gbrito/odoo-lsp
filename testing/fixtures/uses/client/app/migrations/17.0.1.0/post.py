def migrate(cr, version):
    cr.execute("UPDATE x_parcel SET gross_kg = 0")  # possible
